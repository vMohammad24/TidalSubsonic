use actix_session::SessionMiddleware;
use actix_session::storage::CookieSessionStore;
use actix_web::cookie::Key;
use actix_web::{App, HttpServer, web};
use actix_web_prom::PrometheusMetricsBuilder;
use dotenvy::dotenv;
use sha2::{Digest, Sha512};
use std::env;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{Level, info};
use tracing_subscriber::{EnvFilter, FmtSubscriber};

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod api;
mod config;
mod db;
mod metrics;
mod tidal;
mod util;

const JSON_PAYLOAD_LIMIT: usize = 64 * 1024;
const FORM_PAYLOAD_LIMIT: usize = 64 * 1024;

fn configure_routes(cfg: &mut web::ServiceConfig) {
	cfg.route("/health", web::get().to(api::health::health_check))
		.configure(api::auth::config)
		.configure(api::listenbrainz::config)
		.configure(api::portal::config)
		.configure(api::subsonic::config)
		.configure(api::ui::config)
		.configure(api::users::config);
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
	dotenv().ok();
	#[cfg(all(target_os = "linux", target_env = "gnu"))]
	if env::var_os("MALLOC_MMAP_THRESHOLD_").is_none() && env::var_os("GLIBC_TUNABLES").is_none() {
		unsafe {
			libc::mallopt(libc::M_MMAP_THRESHOLD, 512 * 1024);
		}
	}
	let subscriber = FmtSubscriber::builder()
		.with_env_filter(
			EnvFilter::builder()
				.with_default_directive(Level::INFO.into())
				.from_env_lossy(),
		)
		.finish();
	let _ = tracing::subscriber::set_global_default(subscriber);

	let app_config = config::AppConfig::from_env();

	if let Err(error) = util::crypto::init_from_env() {
		tracing::error!(%error, "Invalid or missing ENCRYPTION_KEY");
		std::process::exit(1);
	}

	let tidal_credentials = match tidal::config::TidalCredentials::from_env() {
		Ok(creds) => {
			info!(
				api_token_len = creds.api_token.len(),
				client_id = %creds.client_id,
				client_secret_len = creds.client_secret.len(),
				"Tidal credentials validated"
			);
			creds
		}
		Err(error) => {
			tracing::error!(%error, "Invalid or missing Tidal credentials");
			std::process::exit(1);
		}
	};

	info!("Connecting to database...");
	let db_manager = match db::DbManager::new_with_options(
		&app_config.database_url,
		app_config.db_max_connections,
		app_config.db_idle_timeout_secs,
	)
	.await
	{
		Ok(db) => db,
		Err(e) => {
			tracing::error!("Failed to connect to database: {}", e);
			std::process::exit(1);
		}
	};

	sqlx::migrate!("./migrations")
		.run(&db_manager.pool)
		.await
		.unwrap_or_else(|e| {
			tracing::error!("Failed to run database migrations: {}", e);
			std::process::exit(1);
		});

	let secret_key = match env::var("SESSION_SECRET") {
		Ok(s) => {
			if s.len() < 64 {
				tracing::error!(
					length = s.len(),
					"SESSION_SECRET is too short; must be at least 64 characters"
				);
				std::process::exit(1);
			}
			let mut hasher = Sha512::new();
			hasher.update(s.as_bytes());
			Key::from(&hasher.finalize())
		}
		Err(_) => {
			if cfg!(debug_assertions) {
				info!("No SESSION_SECRET found, generating temporary key for development");
				Key::generate()
			} else {
				tracing::error!(
					"SESSION_SECRET environment variable is required in production (min 64 chars)"
				);
				std::process::exit(1);
			}
		}
	};

	let cancel_token = CancellationToken::new();
	let metrics = metrics::Metrics::new(app_config.prometheus_enabled)
		.map_err(|error| std::io::Error::other(format!("failed to initialize metrics: {error}")))?;
	let (tidal_manager, token_drain_handle) = tidal::manager::TidalClientManager::new(
		&app_config,
		Some(tidal_credentials),
		Arc::new(db_manager.clone()),
		cancel_token.clone(),
		metrics.clone(),
	);

	let bind_addr = format!("{}:{}", app_config.host, app_config.port);
	let http_workers = app_config.http_workers;
	let connections_per_worker = app_config.http_connections_per_worker;
	let prometheus_enabled = app_config.prometheus_enabled;
	let prometheus_port = app_config.prometheus_port;
	info!(workers = http_workers, "Starting server on {}", bind_addr);

	let cancel_token_clone = cancel_token.clone();
	tokio::spawn(async move {
		if let Ok(()) = tokio::signal::ctrl_c().await {
			info!("Ctrl+C signal received, triggering shutdown token...");
			cancel_token_clone.cancel();
		}
	});

	let app_config_data = web::Data::new(app_config);
	let tidal_manager_data = web::Data::new(tidal_manager);
	let db_manager_data = web::Data::new(db_manager);
	let reads = web::Data::new(api::subsonic::reads::Reads::default());
	let metrics_data = web::Data::new(metrics);
	let metrics_server_data = metrics_data.clone();

	let server = if let Some(registry) = metrics_data.registry().cloned() {
		let prometheus = PrometheusMetricsBuilder::new("tss")
			.exclude("/metrics")
			.mask_unmatched_patterns("UNKNOWN")
			.registry(registry)
			.build()
			.map_err(|error| {
				std::io::Error::other(format!("failed to initialize metrics: {error}"))
			})?;
		HttpServer::new(move || {
			App::new()
				.wrap(prometheus.clone())
				.wrap(SessionMiddleware::new(
					CookieSessionStore::default(),
					secret_key.clone(),
				))
				.app_data(web::JsonConfig::default().limit(JSON_PAYLOAD_LIMIT))
				.app_data(web::FormConfig::default().limit(FORM_PAYLOAD_LIMIT))
				.app_data(reads.clone())
				.app_data(app_config_data.clone())
				.app_data(tidal_manager_data.clone())
				.app_data(db_manager_data.clone())
				.app_data(metrics_data.clone())
				.configure(configure_routes)
		})
		.h1_write_buffer_size(api::subsonic::reads::CHUNK)
		.tcp_nodelay(true)
		.workers(http_workers)
		.backlog(4096)
		.max_connections(connections_per_worker)
		.shutdown_timeout(30)
		.bind(bind_addr)?
		.run()
	} else {
		HttpServer::new(move || {
			App::new()
				.wrap(SessionMiddleware::new(
					CookieSessionStore::default(),
					secret_key.clone(),
				))
				.app_data(web::JsonConfig::default().limit(JSON_PAYLOAD_LIMIT))
				.app_data(web::FormConfig::default().limit(FORM_PAYLOAD_LIMIT))
				.app_data(reads.clone())
				.app_data(app_config_data.clone())
				.app_data(tidal_manager_data.clone())
				.app_data(db_manager_data.clone())
				.app_data(metrics_data.clone())
				.configure(configure_routes)
		})
		.h1_write_buffer_size(api::subsonic::reads::CHUNK)
		.tcp_nodelay(true)
		.workers(http_workers)
		.backlog(4096)
		.max_connections(connections_per_worker)
		.shutdown_timeout(30)
		.bind(bind_addr)?
		.run()
	};

	let metrics_server = if prometheus_enabled {
		let server = HttpServer::new(move || {
			App::new()
				.app_data(metrics_server_data.clone())
				.route("/metrics", web::get().to(metrics::endpoint))
		})
		.workers(1)
		.shutdown_timeout(5)
		.bind(("127.0.0.1", prometheus_port))?
		.run();
		info!(
			"Prometheus metrics enabled at http://127.0.0.1:{}/metrics",
			prometheus_port
		);
		Some((server.handle(), tokio::spawn(server)))
	} else {
		None
	};

	let server_res = server.await;
	if let Some((handle, task)) = metrics_server {
		handle.stop(true).await;
		match task.await {
			Ok(Ok(())) => {}
			Ok(Err(error)) => tracing::error!(%error, "Metrics server failed"),
			Err(error) => tracing::error!(%error, "Metrics server task failed"),
		}
	}

	cancel_token.cancel();
	let _ = token_drain_handle.await;

	server_res
}
