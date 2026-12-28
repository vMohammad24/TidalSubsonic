use actix_web::{HttpRequest, HttpResponse, web};
use prometheus::{
	Encoder, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts,
	Registry, TextEncoder,
};
use std::sync::{Arc, OnceLock};
use tss_tidal::observability::TidalObserver;
use tss_tidal::session::Session;

const PROMETHEUS_RENDER_CAPACITY: usize = 16 * 1024;

macro_rules! register_metrics {
	($registry:expr; $($metric:expr),+ $(,)?) => {
		$(
			$registry.register(Box::new($metric.clone()))?;
		)+
	};
}

struct CacheMetrics {
	hits: IntCounter,
	misses: IntCounter,
	entries: IntGauge,
}

impl CacheMetrics {
	fn record(&self, hits: u64, misses: u64, entries: u64) {
		if hits != 0 {
			self.hits.inc_by(hits);
		}
		if misses != 0 {
			self.misses.inc_by(misses);
		}
		self.entries.set(entries as i64);
	}
}

struct MetricsInner {
	registry: Registry,
	subsonic_auth_attempts: IntCounterVec,
	cache_accesses: IntCounterVec,
	tidal_clients_loaded: IntGauge,
	tidal_requests: IntCounterVec,
	tidal_request_duration: HistogramVec,
	tidal_errors: IntCounterVec,
	tidal_requests_in_flight: IntGaugeVec,
	tidal_auth_refreshes: IntCounterVec,
	playback_requests: IntCounterVec,
	playback_bytes: IntCounterVec,
	playback_active_streams: IntGauge,
	playback_startup_duration: HistogramVec,
	cache_entries: IntGaugeVec,
	cache_evictions: IntCounterVec,
	cache_subsonic_user_details: CacheMetrics,
	cache_subsonic_user: CacheMetrics,
	cache_tidal_user: CacheMetrics,
	cache_track: CacheMetrics,
	cache_album: CacheMetrics,
	cache_artist: CacheMetrics,
	cache_album_tracks: CacheMetrics,
	cache_catalog: CacheMetrics,
	hot_auth_success: OnceLock<IntCounter>,
	hot_playback_bytes_proxied: OnceLock<IntCounter>,
	hot_playback_bytes_dash: OnceLock<IntCounter>,
	hot_tidal_in_flight_v1: OnceLock<IntGauge>,
	hot_tidal_in_flight_v2: OnceLock<IntGauge>,
}

impl MetricsInner {
	fn new() -> Result<Self, prometheus::Error> {
		let registry = Registry::new();
		let subsonic_auth_attempts = IntCounterVec::new(
			Opts::new(
				"tss_subsonic_auth_attempts_total",
				"Subsonic authentication attempts by outcome",
			),
			&["outcome"],
		)?;
		let cache_accesses = IntCounterVec::new(
			Opts::new(
				"tss_cache_accesses_total",
				"Application cache accesses by cache and result",
			),
			&["cache", "result"],
		)?;
		let tidal_clients_loaded = IntGauge::new(
			"tss_tidal_clients_loaded",
			"Tidal user clients currently loaded in memory",
		)?;
		let tidal_requests = IntCounterVec::new(
			Opts::new(
				"tss_tidal_requests_total",
				"Logical Tidal API requests by outcome",
			),
			&["api_version", "method", "outcome"],
		)?;
		let tidal_request_duration = HistogramVec::new(
			HistogramOpts::new(
				"tss_tidal_request_duration_seconds",
				"End-to-end Tidal API request latency including retries",
			),
			&["api_version", "method"],
		)?;
		let tidal_errors = IntCounterVec::new(
			Opts::new(
				"tss_tidal_errors_total",
				"Tidal API request errors by category",
			),
			&["api_version", "error"],
		)?;
		let tidal_requests_in_flight = IntGaugeVec::new(
			Opts::new(
				"tss_tidal_requests_in_flight",
				"Tidal API requests currently in flight",
			),
			&["api_version"],
		)?;
		let tidal_auth_refreshes = IntCounterVec::new(
			Opts::new(
				"tss_tidal_auth_refreshes_total",
				"Tidal OAuth token refresh attempts by outcome",
			),
			&["outcome"],
		)?;
		let playback_requests = IntCounterVec::new(
			Opts::new(
				"tss_playback_requests_total",
				"Playback requests by delivery outcome",
			),
			&["outcome"],
		)?;
		let playback_bytes = IntCounterVec::new(
			Opts::new(
				"tss_playback_bytes_total",
				"Audio bytes proxied to clients by delivery type",
			),
			&["delivery"],
		)?;
		let playback_active_streams = IntGauge::new(
			"tss_playback_active_streams",
			"Audio streams currently being proxied",
		)?;
		let playback_startup_duration = HistogramVec::new(
			HistogramOpts::new(
				"tss_playback_startup_duration_seconds",
				"Time from playback request to redirect or first proxy response",
			),
			&["delivery"],
		)?;
		let cache_entries = IntGaugeVec::new(
			Opts::new("tss_cache_entries", "Current entries in application caches"),
			&["cache"],
		)?;
		let cache_evictions = IntCounterVec::new(
			Opts::new(
				"tss_cache_evictions_total",
				"Cache removals by cache and cause",
			),
			&["cache", "cause"],
		)?;

		register_metrics!(registry;
			subsonic_auth_attempts,
			cache_accesses,
			tidal_clients_loaded,
			tidal_requests,
			tidal_request_duration,
			tidal_errors,
			tidal_requests_in_flight,
			tidal_auth_refreshes,
			playback_requests,
			playback_bytes,
			playback_active_streams,
			playback_startup_duration,
			cache_entries,
			cache_evictions,
		);
		#[cfg(target_os = "linux")]
		registry.register(Box::new(
			prometheus::process_collector::ProcessCollector::new(
				std::process::id() as prometheus::process_collector::pid_t,
				"",
			),
		))?;

		let bind_cache = |name: &'static str| -> Result<CacheMetrics, prometheus::Error> {
			Ok(CacheMetrics {
				hits: cache_accesses.get_metric_with_label_values(&[name, "hit"])?,
				misses: cache_accesses.get_metric_with_label_values(&[name, "miss"])?,
				entries: cache_entries.get_metric_with_label_values(&[name])?,
			})
		};

		Ok(Self {
			cache_subsonic_user_details: bind_cache("subsonic_user_details")?,
			cache_subsonic_user: bind_cache("subsonic_user")?,
			cache_tidal_user: bind_cache("tidal_user")?,
			cache_track: bind_cache("track")?,
			cache_album: bind_cache("album")?,
			cache_artist: bind_cache("artist")?,
			cache_album_tracks: bind_cache("album_tracks")?,
			cache_catalog: bind_cache("catalog")?,
			registry,
			subsonic_auth_attempts,
			cache_accesses,
			tidal_clients_loaded,
			tidal_requests,
			tidal_request_duration,
			tidal_errors,
			tidal_requests_in_flight,
			tidal_auth_refreshes,
			playback_requests,
			playback_bytes,
			playback_active_streams,
			playback_startup_duration,
			cache_entries,
			cache_evictions,
			hot_auth_success: OnceLock::new(),
			hot_playback_bytes_proxied: OnceLock::new(),
			hot_playback_bytes_dash: OnceLock::new(),
			hot_tidal_in_flight_v1: OnceLock::new(),
			hot_tidal_in_flight_v2: OnceLock::new(),
		})
	}

	fn cache_metrics(&self, cache: &'static str) -> Option<&CacheMetrics> {
		match cache {
			"subsonic_user_details" => Some(&self.cache_subsonic_user_details),
			"subsonic_user" => Some(&self.cache_subsonic_user),
			"tidal_user" => Some(&self.cache_tidal_user),
			"track" => Some(&self.cache_track),
			"album" => Some(&self.cache_album),
			"artist" => Some(&self.cache_artist),
			"album_tracks" => Some(&self.cache_album_tracks),
			"catalog" => Some(&self.cache_catalog),
			_ => None,
		}
	}

	fn set_cache_entries(&self, cache: &'static str, entries: u64) {
		if let Some(metrics) = self.cache_metrics(cache) {
			metrics.entries.set(entries as i64);
		} else {
			self.cache_entries
				.with_label_values(&[cache])
				.set(entries as i64);
		}
	}

	fn record_cache_access(&self, cache: &'static str, result: &'static str, entries: u64) {
		if let Some(metrics) = self.cache_metrics(cache) {
			match result {
				"hit" => return metrics.record(1, 0, entries),
				"miss" => return metrics.record(0, 1, entries),
				_ => {}
			}
		}
		self.cache_accesses
			.with_label_values(&[cache, result])
			.inc();
		self.set_cache_entries(cache, entries);
	}

	fn inc_in_flight(&self, api_version: &'static str) {
		match api_version {
			"v1" => self
				.hot_tidal_in_flight_v1
				.get_or_init(|| self.tidal_requests_in_flight.with_label_values(&["v1"]))
				.inc(),
			"v2" => self
				.hot_tidal_in_flight_v2
				.get_or_init(|| self.tidal_requests_in_flight.with_label_values(&["v2"]))
				.inc(),
			_ => self
				.tidal_requests_in_flight
				.with_label_values(&[api_version])
				.inc(),
		}
	}

	fn dec_in_flight(&self, api_version: &'static str) {
		match api_version {
			"v1" => self
				.hot_tidal_in_flight_v1
				.get_or_init(|| self.tidal_requests_in_flight.with_label_values(&["v1"]))
				.dec(),
			"v2" => self
				.hot_tidal_in_flight_v2
				.get_or_init(|| self.tidal_requests_in_flight.with_label_values(&["v2"]))
				.dec(),
			_ => self
				.tidal_requests_in_flight
				.with_label_values(&[api_version])
				.dec(),
		}
	}
}

impl TidalObserver for MetricsInner {
	fn request_started(&self, api_version: &'static str, _method: &'static str) {
		self.inc_in_flight(api_version);
	}

	fn request_finished(
		&self,
		api_version: &'static str,
		method: &'static str,
		outcome: &'static str,
		duration_seconds: f64,
	) {
		self.dec_in_flight(api_version);
		self.tidal_requests
			.with_label_values(&[api_version, method, outcome])
			.inc();
		self.tidal_request_duration
			.with_label_values(&[api_version, method])
			.observe(duration_seconds);
		if outcome != "success" {
			self.tidal_errors
				.with_label_values(&[api_version, outcome])
				.inc();
		}
	}

	fn auth_refresh_finished(&self, outcome: &'static str) {
		self.tidal_auth_refreshes
			.with_label_values(&[outcome])
			.inc();
	}

	fn catalog_cache_accesses(&self, hits: u64, misses: u64, entries: u64) {
		self.cache_catalog.record(hits, misses, entries);
	}

	fn page_cache_access(&self, hit: bool) {
		self.cache_accesses
			.with_label_values(&["catalog_pages", if hit { "hit" } else { "miss" }])
			.inc();
	}

	fn cache_access(&self, cache: &'static str, result: &'static str, entries: u64) {
		if matches!(result, "hit" | "miss") {
			self.record_cache_access(cache, result, entries);
		} else {
			self.set_cache_entries(cache, entries);
		}
	}
}

#[derive(Clone)]
pub struct Metrics {
	inner: Option<Arc<MetricsInner>>,
}

impl Metrics {
	pub fn new(enabled: bool) -> Result<Self, prometheus::Error> {
		let inner = if enabled {
			Some(Arc::new(MetricsInner::new()?))
		} else {
			None
		};
		Ok(Self { inner })
	}

	pub fn registry(&self) -> Option<&Registry> {
		self.inner.as_ref().map(|inner| &inner.registry)
	}

	pub fn start_playback_stream(&self) -> ActivePlaybackStream {
		let gauge = self.inner.as_ref().map(|inner| {
			inner.playback_active_streams.inc();
			inner.playback_active_streams.clone()
		});
		ActivePlaybackStream { gauge }
	}

	pub fn observe_tidal_session(&self, session: Session) -> Session {
		if let Some(inner) = &self.inner {
			let observer: Arc<dyn TidalObserver> = Arc::<MetricsInner>::clone(inner);
			session.with_observer(observer)
		} else {
			session
		}
	}

	pub fn record_auth_attempt(&self, outcome: &'static str) {
		let Some(inner) = &self.inner else {
			return;
		};
		if outcome == "success" {
			inner
				.hot_auth_success
				.get_or_init(|| inner.subsonic_auth_attempts.with_label_values(&["success"]))
				.inc();
		} else {
			inner
				.subsonic_auth_attempts
				.with_label_values(&[outcome])
				.inc();
		}
	}

	pub fn record_playback_outcome(&self, outcome: &'static str) {
		let Some(inner) = &self.inner else {
			return;
		};
		inner.playback_requests.with_label_values(&[outcome]).inc();
	}

	pub fn record_playback_started(&self, delivery: &'static str, started_at: std::time::Instant) {
		let Some(inner) = &self.inner else {
			return;
		};
		inner.playback_requests.with_label_values(&[delivery]).inc();
		inner
			.playback_startup_duration
			.with_label_values(&[delivery])
			.observe(started_at.elapsed().as_secs_f64());
	}

	pub fn record_playback_bytes(&self, delivery: &'static str, bytes: usize) {
		let Some(inner) = &self.inner else {
			return;
		};
		let count = bytes as u64;
		match delivery {
			"proxied" => inner
				.hot_playback_bytes_proxied
				.get_or_init(|| inner.playback_bytes.with_label_values(&["proxied"]))
				.inc_by(count),
			"dash" => inner
				.hot_playback_bytes_dash
				.get_or_init(|| inner.playback_bytes.with_label_values(&["dash"]))
				.inc_by(count),
			_ => inner
				.playback_bytes
				.with_label_values(&[delivery])
				.inc_by(count),
		}
	}

	pub fn record_cache_access(&self, cache: &'static str, result: &'static str, entries: u64) {
		let Some(inner) = &self.inner else {
			return;
		};
		inner.record_cache_access(cache, result, entries);
	}

	pub fn set_cache_entries(&self, cache: &'static str, entries: u64) {
		let Some(inner) = &self.inner else {
			return;
		};
		inner.set_cache_entries(cache, entries);
	}

	pub fn record_cache_eviction(&self, cache: &'static str, cause: &'static str) {
		let Some(inner) = &self.inner else {
			return;
		};
		inner
			.cache_evictions
			.with_label_values(&[cache, cause])
			.inc();
		if cause != "replaced" {
			if let Some(metrics) = inner.cache_metrics(cache) {
				metrics.entries.dec();
			} else {
				inner.cache_entries.with_label_values(&[cache]).dec();
			}
		}
	}

	pub fn set_tidal_clients_loaded(&self, clients: usize) {
		let Some(inner) = &self.inner else {
			return;
		};
		inner.tidal_clients_loaded.set(clients as i64);
		inner.set_cache_entries("tidal_user", clients as u64);
	}
}

pub struct ActivePlaybackStream {
	gauge: Option<IntGauge>,
}

impl Drop for ActivePlaybackStream {
	fn drop(&mut self) {
		if let Some(gauge) = &self.gauge {
			gauge.dec();
		}
	}
}

impl TidalObserver for Metrics {
	fn request_started(&self, api_version: &'static str, method: &'static str) {
		if let Some(inner) = &self.inner {
			inner.request_started(api_version, method);
		}
	}

	fn request_finished(
		&self,
		api_version: &'static str,
		method: &'static str,
		outcome: &'static str,
		duration_seconds: f64,
	) {
		if let Some(inner) = &self.inner {
			inner.request_finished(api_version, method, outcome, duration_seconds);
		}
	}

	fn auth_refresh_finished(&self, outcome: &'static str) {
		if let Some(inner) = &self.inner {
			inner.auth_refresh_finished(outcome);
		}
	}

	fn catalog_cache_accesses(&self, hits: u64, misses: u64, entries: u64) {
		if let Some(inner) = &self.inner {
			inner.catalog_cache_accesses(hits, misses, entries);
		}
	}

	fn page_cache_access(&self, hit: bool) {
		if let Some(inner) = &self.inner {
			inner.page_cache_access(hit);
		}
	}

	fn cache_access(&self, cache: &'static str, result: &'static str, entries: u64) {
		if let Some(inner) = &self.inner {
			inner.cache_access(cache, result, entries);
		}
	}
}

pub async fn endpoint(req: HttpRequest, metrics: web::Data<Metrics>) -> HttpResponse {
	let Some(inner) = &metrics.inner else {
		return HttpResponse::NotFound().finish();
	};

	let is_localhost = req.peer_addr().is_some_and(|addr| addr.ip().is_loopback());
	if !is_localhost {
		return HttpResponse::Forbidden().finish();
	}

	let mut body = Vec::with_capacity(PROMETHEUS_RENDER_CAPACITY);
	if let Err(error) = TextEncoder::new().encode(&inner.registry.gather(), &mut body) {
		tracing::error!(%error, "Failed to encode Prometheus metrics");
		return HttpResponse::InternalServerError().finish();
	}

	HttpResponse::Ok()
		.content_type("text/plain; version=0.0.4; charset=utf-8")
		.body(body)
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::{App, http::StatusCode, test};
	use std::net::{IpAddr, Ipv4Addr, SocketAddr};

	#[actix_web::test]
	async fn test_metrics_endpoint_allows_ipv4_localhost() {
		let app = test::init_service(
			App::new()
				.app_data(web::Data::new(Metrics::new(true).expect("metrics")))
				.route("/metrics", web::get().to(endpoint)),
		)
		.await;
		let request = test::TestRequest::get()
			.uri("/metrics")
			.peer_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234))
			.to_request();

		let response = test::call_service(&app, request).await;
		assert_eq!(response.status(), StatusCode::OK);
	}

	#[actix_web::test]
	async fn test_metrics_endpoint_allows_ipv6_localhost() {
		let app = test::init_service(
			App::new()
				.app_data(web::Data::new(Metrics::new(true).expect("metrics")))
				.route("/metrics", web::get().to(endpoint)),
		)
		.await;
		let request = test::TestRequest::get()
			.uri("/metrics")
			.peer_addr(SocketAddr::new(
				IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
				1234,
			))
			.to_request();

		let response = test::call_service(&app, request).await;
		assert_eq!(response.status(), StatusCode::OK);
	}

	#[actix_web::test]
	async fn test_metrics_endpoint_rejects_non_localhost() {
		let app = test::init_service(
			App::new()
				.app_data(web::Data::new(Metrics::new(true).expect("metrics")))
				.route("/metrics", web::get().to(endpoint)),
		)
		.await;
		let request = test::TestRequest::get()
			.uri("/metrics")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
				1234,
			))
			.to_request();

		let response = test::call_service(&app, request).await;
		assert_eq!(response.status(), StatusCode::FORBIDDEN);
	}

	#[actix_web::test]
	async fn test_metrics_disabled_has_no_registry_and_returns_not_found() {
		let metrics = Metrics::new(false).expect("disabled metrics");
		assert!(metrics.registry().is_none());
		metrics.record_auth_attempt("success");
		metrics.record_playback_bytes("proxied", 4096);
		metrics.record_cache_access("subsonic_user_details", "hit", 1);
		metrics.catalog_cache_accesses(2, 3, 9);
		let _stream = metrics.start_playback_stream();

		let app = test::init_service(
			App::new()
				.app_data(web::Data::new(metrics))
				.route("/metrics", web::get().to(endpoint)),
		)
		.await;
		let request = test::TestRequest::get()
			.uri("/metrics")
			.peer_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234))
			.to_request();

		let response = test::call_service(&app, request).await;
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	#[actix_web::test]
	async fn metadata_metrics_count_queries_and_ignore_cache_inserts() {
		use tss_tidal::api::TidalApi;
		use tss_tidal::session::SessionOptions;

		let metrics = Metrics::new(true).expect("metrics");
		let session = metrics.observe_tidal_session(Session::new(SessionOptions::default(), None));
		let api = TidalApi::new(Arc::new(session), false);
		api.observe_catalog_cache(3, 4, 6);
		api.observe_catalog_cache(2, 0, 7);

		let labels = ["track", "album", "artist", "album_tracks"];
		for cache in labels {
			metrics.cache_access(cache, "miss", 1);
			metrics.cache_access(cache, "hit", 1);
			metrics.cache_access(cache, "insert", 2);
		}
		let registry = metrics.registry().expect("registry");
		let text = TextEncoder::new()
			.encode_to_string(&registry.gather())
			.expect("metrics text");
		for cache in labels {
			for result in ["hit", "miss"] {
				assert!(text.contains(&format!(
					r#"tss_cache_accesses_total{{cache="{cache}",result="{result}"}} 1"#
				)));
			}
			assert!(text.contains(&format!(r#"tss_cache_entries{{cache="{cache}"}} 2"#)));
		}
		assert!(text.contains(r#"tss_cache_accesses_total{cache="catalog",result="hit"} 5"#));
		assert!(text.contains(r#"tss_cache_accesses_total{cache="catalog",result="miss"} 4"#));
		assert!(text.contains(r#"tss_cache_entries{cache="catalog"} 7"#));
		assert!(!text.contains(r#"result="insert""#));
	}

	#[actix_web::test]
	async fn test_metrics_hot_path_recording_renders_expected_series() {
		let metrics = Metrics::new(true).expect("enabled metrics");
		assert!(metrics.registry().is_some());

		metrics.record_auth_attempt("success");
		metrics.record_auth_attempt("success");
		metrics.record_playback_bytes("proxied", 1024);
		metrics.record_playback_bytes("proxied", 2048);
		metrics.record_playback_bytes("dash", 512);
		metrics.record_cache_access("subsonic_user_details", "hit", 7);
		metrics.record_cache_access("subsonic_user_details", "miss", 8);
		metrics.request_started("v1", "GET");
		metrics.request_finished("v1", "GET", "success", 0.05);

		let app = test::init_service(
			App::new()
				.app_data(web::Data::new(metrics))
				.route("/metrics", web::get().to(endpoint)),
		)
		.await;
		let request = test::TestRequest::get()
			.uri("/metrics")
			.peer_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234))
			.to_request();

		let response = test::call_service(&app, request).await;
		assert_eq!(response.status(), StatusCode::OK);
		let body = test::read_body(response).await;
		let text = std::str::from_utf8(&body).expect("utf8 metrics");
		assert!(text.contains(r#"tss_subsonic_auth_attempts_total{outcome="success"} 2"#));
		assert!(text.contains(r#"tss_playback_bytes_total{delivery="proxied"} 3072"#));
		assert!(text.contains(r#"tss_playback_bytes_total{delivery="dash"} 512"#));
		assert!(
			text.contains(
				r#"tss_cache_accesses_total{cache="subsonic_user_details",result="hit"} 1"#
			)
		);
		assert!(text.contains(r#"tss_cache_entries{cache="subsonic_user_details"} 8"#));
		assert!(text.contains(r#"tss_tidal_requests_in_flight{api_version="v1"} 0"#));
	}
}
