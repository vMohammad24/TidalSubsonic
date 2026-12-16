use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

use crate::config::AppConfig;
use crate::db::{DbManager, StoredTokens};
use crate::metrics::Metrics;
use crate::tidal::{
	config::TidalCredentials,
	error::TidalError,
	session::{Session, SessionOptions, TokenUpdate},
};
use crate::util::crypto::{CryptoError, decrypt_string, encrypt_string};
use chrono::{TimeZone, Utc};
use moka::future::Cache;
use moka::notification::RemovalCause;
use tokio::sync::mpsc::{Sender, channel};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
pub(crate) static GLOBAL_CONFIG_TEST_LOCK: tokio::sync::Mutex<()> =
	tokio::sync::Mutex::const_new(());

#[derive(Debug, thiserror::Error)]
enum TokenPersistError {
	#[error("Failed to encrypt Tidal token: {0}")]
	Crypto(#[from] CryptoError),
	#[error("Failed to persist Tidal tokens in database: {0}")]
	Database(#[from] sqlx::Error),
}

#[derive(Clone)]
struct CachedSubsonicClient {
	tidal_user_id: String,
	session: Arc<Session>,
}

fn encrypt_tokens_with<F>(
	access_token: &str,
	refresh_token: Option<&str>,
	encrypt: F,
) -> Result<(String, Option<String>), CryptoError>
where
	F: Fn(&str) -> Result<String, CryptoError>,
{
	let encrypted_access = encrypt(access_token)?;
	let encrypted_refresh = refresh_token.map(&encrypt).transpose()?;
	Ok((encrypted_access, encrypted_refresh))
}

fn decrypt_stored_tokens_with<F>(
	tidal_user_id: &str,
	stored_tokens: Option<&StoredTokens>,
	decrypt: F,
) -> Result<(Option<String>, Option<String>), TidalError>
where
	F: Fn(&str) -> Result<String, CryptoError>,
{
	let Some(tokens) = stored_tokens else {
		return Ok((None, None));
	};

	let access_token = match tokens.access_token.as_deref() {
		Some(raw) => match decrypt(raw) {
			Ok(plain) => Some(plain),
			Err(error) => {
				tracing::error!(
					tidal_user_id = %tidal_user_id,
					token_kind = "access_token",
					%error,
					"Failed to decrypt stored Tidal access token; refusing to send raw ciphertext"
				);
				return Err(TidalError::Authentication(
					"Stored Tidal access token could not be decrypted; please re-authenticate"
						.to_string(),
				));
			}
		},
		None => None,
	};

	let refresh_token = match tokens.refresh_token.as_deref() {
		Some(raw) => match decrypt(raw) {
			Ok(plain) => Some(plain),
			Err(error) => {
				tracing::warn!(
					tidal_user_id = %tidal_user_id,
					token_kind = "refresh_token",
					%error,
					"Failed to decrypt stored Tidal refresh token; ignoring corrupted value"
				);
				None
			}
		},
		None => None,
	};

	Ok((access_token, refresh_token))
}

#[derive(Clone)]
pub struct TidalClientManager {
	user_clients: Arc<RwLock<HashMap<String, Arc<Session>>>>,
	global_client: Arc<Session>,
	default_country_code: String,
	request_timeout: Duration,
	max_http_retries: u32,
	credentials: Option<TidalCredentials>,
	pub db: Arc<DbManager>,
	token_update_tx: Sender<TokenUpdate>,
	subsonic_user_cache: Cache<String, CachedSubsonicClient>,
	metrics: Metrics,
}

impl TidalClientManager {
	pub fn new(
		app_config: &AppConfig,
		credentials: Option<TidalCredentials>,
		db: Arc<DbManager>,
		cancel_token: CancellationToken,
		metrics: Metrics,
	) -> (Self, tokio::task::JoinHandle<()>) {
		let request_timeout = Duration::from_secs(app_config.request_timeout_secs.max(1));
		let max_http_retries = app_config.max_http_retries;
		let cache_ttl = Duration::from_secs(app_config.cache_ttl_secs.max(1));

		crate::tidal::api::set_cache_ttl(cache_ttl);
		crate::tidal::media::set_default_dash_concurrency(app_config.dash_stream_concurrency);

		let (tx, mut rx) = channel::<TokenUpdate>(100);
		let db_clone = db.clone();

		let handle = tokio::spawn(async move {
			loop {
				tokio::select! {
					_ = cancel_token.cancelled() => {
						tracing::info!("Shutdown signal received: draining remaining token updates...");
						rx.close();
						while let Some(update) = rx.recv().await {
							let user_id = update.user_id;
							if let Err(error) = Self::persist_token_update(&db_clone, update).await {
								tracing::error!(
									user_id,
									%error,
									"Failed to persist refreshed Tidal tokens during shutdown drain"
								);
							}
						}
						break;
					}
					maybe_update = rx.recv() => {
						match maybe_update {
							Some(update) => {
								let user_id = update.user_id;
								if let Err(error) = Self::persist_token_update(&db_clone, update).await {
									tracing::error!(
										user_id,
										%error,
										"Failed to persist refreshed Tidal tokens"
									);
								}
							}
							None => break,
						}
					}
				}
			}
		});

		let global_options = SessionOptions {
			country_code: Some(app_config.default_country_code.clone()),
			request_timeout: Some(request_timeout),
			max_http_retries: Some(max_http_retries),
			credentials: credentials.clone(),
			..Default::default()
		};
		let global_client =
			metrics.observe_tidal_session(Session::new(global_options, Some(tx.clone())));
		let eviction_metrics = metrics.clone();
		let subsonic_user_cache = Cache::builder()
			.time_to_live(cache_ttl)
			.max_capacity(1000)
			.eviction_listener(move |_, _, cause| {
				let cause = match cause {
					RemovalCause::Expired => "expired",
					RemovalCause::Explicit => "explicit",
					RemovalCause::Replaced => "replaced",
					RemovalCause::Size => "size",
				};
				eviction_metrics.record_cache_eviction("subsonic_user", cause);
			})
			.build();

		(
			Self {
				user_clients: Arc::new(RwLock::new(HashMap::new())),
				global_client: Arc::new(global_client),
				default_country_code: app_config.default_country_code.clone(),
				request_timeout,
				max_http_retries,
				credentials,
				db,
				token_update_tx: tx,
				subsonic_user_cache,
				metrics,
			},
			handle,
		)
	}

	async fn persist_token_update(
		db: &DbManager,
		update: TokenUpdate,
	) -> Result<(), TokenPersistError> {
		let user_id_str = update.user_id.to_string();
		let (encrypted_access, encrypted_refresh) = encrypt_tokens_with(
			&update.access_token,
			update.refresh_token.as_deref(),
			encrypt_string,
		)?;

		db.save_tokens(
			&user_id_str,
			StoredTokens {
				access_token: Some(encrypted_access),
				refresh_token: encrypted_refresh,
				token_expiry: update
					.token_expiry
					.and_then(|ts| Utc.timestamp_opt(ts as i64, 0).single()),
				last_data_request: None,
			},
		)
		.await?;
		Ok(())
	}

	pub fn get_global_client(&self) -> Arc<Session> {
		Arc::clone(&self.global_client)
	}

	pub fn new_ephemeral_session(&self) -> Session {
		let options = SessionOptions {
			country_code: Some(self.default_country_code.clone()),
			request_timeout: Some(self.request_timeout),
			max_http_retries: Some(self.max_http_retries),
			credentials: self.credentials.clone(),
			..Default::default()
		};
		self.metrics
			.observe_tidal_session(Session::new(options, None))
	}

	pub async fn invalidate_subsonic_user(&self, username: &str) {
		self.subsonic_user_cache.invalidate(username).await;
		self.update_cache_entries();
	}

	pub async fn get_client_for_subsonic_user(
		&self,
		subsonic_username: &str,
	) -> Result<Arc<Session>, TidalError> {
		if let Some(entry) = self.subsonic_user_cache.get(subsonic_username).await {
			self.record_subsonic_cache_access("hit");
			return Ok(entry.session);
		}
		self.record_subsonic_cache_access("miss");

		let Some(tidal_id) = self
			.db
			.get_tidal_user_for_subsonic(subsonic_username)
			.await
			.map_err(|e| TidalError::Unexpected(e.to_string()))?
		else {
			return Err(TidalError::Authentication(
				"No Tidal account linked to this Subsonic user. Please link your account via the web UI.".to_string(),
			));
		};

		let client = self.get_client_for_tidal_user(&tidal_id).await?;
		self.subsonic_user_cache
			.insert(
				subsonic_username.to_string(),
				CachedSubsonicClient {
					tidal_user_id: tidal_id,
					session: Arc::clone(&client),
				},
			)
			.await;
		self.update_cache_entries();
		Ok(client)
	}

	pub async fn get_client_for_tidal_user(
		&self,
		tidal_user_id: &str,
	) -> Result<Arc<Session>, TidalError> {
		let clients = self.user_clients.read().await;
		if let Some(client) = clients.get(tidal_user_id) {
			self.metrics
				.record_cache_access("tidal_user", "hit", clients.len() as u64);
			return Ok(Arc::clone(client));
		}
		self.metrics
			.record_cache_access("tidal_user", "miss", clients.len() as u64);
		drop(clients);

		let stored_tokens = self
			.db
			.get_tokens_by_tidal_id(tidal_user_id)
			.await
			.map_err(|e| TidalError::Unexpected(e.to_string()))?;

		let (access_token, refresh_token) =
			decrypt_stored_tokens_with(tidal_user_id, stored_tokens.as_ref(), decrypt_string)?;

		let options = SessionOptions {
			country_code: Some(self.default_country_code.clone()),
			access_token,
			refresh_token,
			token_expiry: stored_tokens
				.as_ref()
				.and_then(|t| t.token_expiry.map(|dt| dt.timestamp() as u64)),
			request_timeout: Some(self.request_timeout),
			max_http_retries: Some(self.max_http_retries),
			credentials: self.credentials.clone(),
			..Default::default()
		};

		let mut session = self
			.metrics
			.observe_tidal_session(Session::new(options, Some(self.token_update_tx.clone())));
		if let Ok(id) = tidal_user_id.parse::<i64>() {
			session.user_id = Some(id);
		}
		let client = Arc::new(session);

		let mut clients_write = self.user_clients.write().await;
		let client = clients_write
			.entry(tidal_user_id.to_string())
			.or_insert(client)
			.clone();
		self.metrics.set_tidal_clients_loaded(clients_write.len());
		Ok(client)
	}

	async fn evict_in_memory_sessions_for_tidal_user(
		&self,
		tidal_user_id: &str,
		fresh_tokens: Option<(&str, Option<&str>, Option<u64>)>,
	) {
		{
			let mut clients = self.user_clients.write().await;
			if let Some(existing) = clients.remove(tidal_user_id) {
				let mut opts = existing.options.write().unwrap_or_else(|e| e.into_inner());
				match fresh_tokens {
					Some((access_token, refresh_token, token_expiry)) => {
						opts.access_token = Some(access_token.to_string());
						opts.refresh_token = refresh_token.map(str::to_string);
						opts.token_expiry = token_expiry;
					}
					None => {
						opts.access_token = None;
						opts.refresh_token = None;
						opts.token_expiry = None;
						opts.session_id = None;
					}
				}
			}
			self.metrics.set_tidal_clients_loaded(clients.len());
		}

		let cached_usernames: Vec<String> = self
			.subsonic_user_cache
			.iter()
			.filter_map(|(username, entry)| {
				(entry.tidal_user_id == tidal_user_id).then(|| (*username).clone())
			})
			.collect();
		for username in cached_usernames {
			self.invalidate_subsonic_user(&username).await;
			if fresh_tokens.is_none() {
				crate::api::subsonic::middleware::invalidate_subsonic_user_cache(&username);
			}
		}
	}

	async fn evict_cached_sessions_for_tidal_user(
		&self,
		tidal_user_id: &str,
		fresh_tokens: Option<(&str, Option<&str>, Option<u64>)>,
	) {
		self.evict_in_memory_sessions_for_tidal_user(tidal_user_id, fresh_tokens)
			.await;

		if let Ok(users) = self.db.list_users_for_tidal_account(tidal_user_id).await {
			for username in users {
				self.invalidate_subsonic_user(&username).await;
				if fresh_tokens.is_none() {
					crate::api::subsonic::middleware::invalidate_subsonic_user_cache(&username);
				}
			}
		}
		self.update_cache_entries();
	}

	pub async fn save_tokens_for_tidal_user(
		&self,
		tidal_user_id: &str,
		access_token: String,
		refresh_token: Option<String>,
		token_expiry: Option<u64>,
	) -> Result<(), TidalError> {
		let (encrypted_access, encrypted_refresh) =
			encrypt_tokens_with(&access_token, refresh_token.as_deref(), encrypt_string).map_err(
				|e| TidalError::Unexpected(format!("Failed to encrypt Tidal tokens: {e}")),
			)?;

		self.db
			.save_tokens(
				tidal_user_id,
				StoredTokens {
					access_token: Some(encrypted_access),
					refresh_token: encrypted_refresh,
					token_expiry: token_expiry
						.and_then(|ts| Utc.timestamp_opt(ts as i64, 0).single()),
					last_data_request: None,
				},
			)
			.await
			.map_err(|e| TidalError::Unexpected(e.to_string()))?;

		self.evict_cached_sessions_for_tidal_user(
			tidal_user_id,
			Some((&access_token, refresh_token.as_deref(), token_expiry)),
		)
		.await;

		Ok(())
	}

	pub async fn clear_tokens_for_tidal_user(&self, tidal_user_id: &str) -> Result<(), TidalError> {
		self.evict_cached_sessions_for_tidal_user(tidal_user_id, None)
			.await;

		self.db
			.delete_tokens(tidal_user_id)
			.await
			.map_err(|e| TidalError::Unexpected(e.to_string()))
	}

	fn update_cache_entries(&self) {
		self.metrics
			.set_cache_entries("subsonic_user", self.subsonic_user_cache.entry_count());
	}

	fn record_subsonic_cache_access(&self, result: &'static str) {
		self.metrics.record_cache_access(
			"subsonic_user",
			result,
			self.subsonic_user_cache.entry_count(),
		);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::util::crypto::{CryptoCipher, ENCRYPTION_KEY_LEN};
	use sqlx::postgres::PgPoolOptions;

	fn make_test_manager(app_config: &AppConfig) -> (TidalClientManager, CancellationToken) {
		let pool = PgPoolOptions::new()
			.connect_lazy("postgres://postgres:postgres@127.0.0.1:5432/tss")
			.expect("lazy postgres pool");
		let db = Arc::new(DbManager { pool });
		let cancel = CancellationToken::new();
		let metrics = Metrics::new(false).expect("metrics");
		let creds = TidalCredentials::new("api-token", "client-id", "client-secret");
		let (manager, _handle) =
			TidalClientManager::new(app_config, Some(creds), db, cancel.clone(), metrics);
		(manager, cancel)
	}

	#[tokio::test]
	async fn test_manager_wires_app_config_options() {
		let _lock = GLOBAL_CONFIG_TEST_LOCK.lock().await;
		let mut config = AppConfig::from_env();
		config.default_country_code = "DE".to_string();
		config.request_timeout_secs = 27;
		config.max_http_retries = 5;
		config.dash_stream_concurrency = 9;
		config.cache_ttl_secs = 420;

		let (manager, cancel) = make_test_manager(&config);
		let global = manager.get_global_client();
		assert_eq!(global.country_code(), "DE");
		assert_eq!(global.request_timeout(), Duration::from_secs(27));
		assert_eq!(global.max_http_retries(), 5);

		let ephemeral = manager.new_ephemeral_session();
		assert_eq!(ephemeral.country_code(), "DE");
		assert_eq!(ephemeral.request_timeout(), Duration::from_secs(27));
		assert_eq!(ephemeral.max_http_retries(), 5);
		assert!(ephemeral.options.read().unwrap().credentials.is_some());

		assert_eq!(crate::tidal::api::cache_ttl(), Duration::from_secs(420));
		assert_eq!(crate::tidal::media::default_dash_concurrency(), 9);
		cancel.cancel();
	}

	#[tokio::test]
	async fn test_evict_in_memory_sessions_updates_and_evicts_user_and_subsonic_caches() {
		let _lock = GLOBAL_CONFIG_TEST_LOCK.lock().await;
		let config = AppConfig::from_env();
		let (manager, cancel) = make_test_manager(&config);

		let stale_session = Arc::new(Session::new(
			SessionOptions {
				access_token: Some("old_access".to_string()),
				refresh_token: Some("old_refresh".to_string()),
				token_expiry: Some(100),
				..Default::default()
			},
			None,
		));
		let other_session = Arc::new(Session::new(
			SessionOptions {
				access_token: Some("other_access".to_string()),
				..Default::default()
			},
			None,
		));

		{
			let mut clients = manager.user_clients.write().await;
			clients.insert("12345".to_string(), Arc::clone(&stale_session));
			clients.insert("99999".to_string(), Arc::clone(&other_session));
		}
		manager
			.subsonic_user_cache
			.insert(
				"alice".to_string(),
				CachedSubsonicClient {
					tidal_user_id: "12345".to_string(),
					session: Arc::clone(&stale_session),
				},
			)
			.await;
		manager
			.subsonic_user_cache
			.insert(
				"bob".to_string(),
				CachedSubsonicClient {
					tidal_user_id: "99999".to_string(),
					session: Arc::clone(&other_session),
				},
			)
			.await;

		manager
			.evict_in_memory_sessions_for_tidal_user(
				"12345",
				Some(("fresh_access", Some("fresh_refresh"), Some(999_999))),
			)
			.await;

		// Evicted from user_clients and subsonic_user_cache for tidal user 12345.
		{
			let clients = manager.user_clients.read().await;
			assert!(!clients.contains_key("12345"));
			assert!(clients.contains_key("99999"));
		}
		assert!(manager.subsonic_user_cache.get("alice").await.is_none());
		assert!(manager.subsonic_user_cache.get("bob").await.is_some());

		// Any in-flight holder of the previous Arc<Session> also gets fresh tokens.
		{
			let opts = stale_session.options.read().unwrap();
			assert_eq!(opts.access_token.as_deref(), Some("fresh_access"));
			assert_eq!(opts.refresh_token.as_deref(), Some("fresh_refresh"));
			assert_eq!(opts.token_expiry, Some(999_999));
		}

		cancel.cancel();
	}

	#[tokio::test]
	async fn test_invalidate_subsonic_user_evicts_only_target() {
		let _lock = GLOBAL_CONFIG_TEST_LOCK.lock().await;
		let config = AppConfig::from_env();
		let (manager, cancel) = make_test_manager(&config);
		let session = manager.get_global_client();

		manager
			.subsonic_user_cache
			.insert(
				"alice".to_string(),
				CachedSubsonicClient {
					tidal_user_id: "1".to_string(),
					session: Arc::clone(&session),
				},
			)
			.await;
		manager
			.subsonic_user_cache
			.insert(
				"bob".to_string(),
				CachedSubsonicClient {
					tidal_user_id: "1".to_string(),
					session,
				},
			)
			.await;

		manager.invalidate_subsonic_user("alice").await;

		assert!(manager.subsonic_user_cache.get("alice").await.is_none());
		assert!(manager.subsonic_user_cache.get("bob").await.is_some());
		cancel.cancel();
	}

	#[tokio::test]
	async fn test_clearing_tidal_user_evicts_middleware_and_manager_subsonic_caches() {
		let _lock = GLOBAL_CONFIG_TEST_LOCK.lock().await;
		let config = AppConfig::from_env();
		let (manager, cancel) = make_test_manager(&config);

		let cleared_user = "manager-clear-test-target";
		let preserved_user = "manager-clear-test-other";
		let target_session = Arc::new(Session::new(
			SessionOptions {
				access_token: Some("secret_access".to_string()),
				refresh_token: Some("secret_refresh".to_string()),
				token_expiry: Some(500),
				..Default::default()
			},
			None,
		));
		let other_session = Arc::new(Session::new(SessionOptions::default(), None));

		{
			let mut clients = manager.user_clients.write().await;
			clients.insert("tidal-clear-1".to_string(), Arc::clone(&target_session));
			clients.insert("tidal-keep-2".to_string(), Arc::clone(&other_session));
		}
		manager
			.subsonic_user_cache
			.insert(
				cleared_user.to_string(),
				CachedSubsonicClient {
					tidal_user_id: "tidal-clear-1".to_string(),
					session: Arc::clone(&target_session),
				},
			)
			.await;
		manager
			.subsonic_user_cache
			.insert(
				preserved_user.to_string(),
				CachedSubsonicClient {
					tidal_user_id: "tidal-keep-2".to_string(),
					session: Arc::clone(&other_session),
				},
			)
			.await;
		crate::api::subsonic::middleware::insert_test_subsonic_user_cache(
			cleared_user,
			"tidal-clear-1",
		);
		crate::api::subsonic::middleware::insert_test_subsonic_user_cache(
			preserved_user,
			"tidal-keep-2",
		);

		manager
			.evict_in_memory_sessions_for_tidal_user("tidal-clear-1", None)
			.await;

		assert!(
			manager
				.subsonic_user_cache
				.get(cleared_user)
				.await
				.is_none()
		);
		assert!(
			manager
				.subsonic_user_cache
				.get(preserved_user)
				.await
				.is_some()
		);
		assert!(!crate::api::subsonic::middleware::is_subsonic_user_cached(
			cleared_user
		));
		assert!(crate::api::subsonic::middleware::is_subsonic_user_cached(
			preserved_user
		));
		{
			let opts = target_session.options.read().unwrap();
			assert!(opts.access_token.is_none());
			assert!(opts.refresh_token.is_none());
			assert!(opts.token_expiry.is_none());
		}

		crate::api::subsonic::middleware::invalidate_subsonic_user_cache(preserved_user);
		cancel.cancel();
	}

	#[test]
	fn test_encrypt_tokens_propagates_errors_instead_of_null() {
		let cipher = CryptoCipher::from_bytes(&[0x33u8; ENCRYPTION_KEY_LEN]);
		let (enc_access, enc_refresh) =
			encrypt_tokens_with("access-val", Some("refresh-val"), |s| cipher.encrypt(s))
				.expect("encryption should succeed");
		assert_eq!(cipher.decrypt(&enc_access).unwrap(), "access-val");
		assert_eq!(
			cipher.decrypt(enc_refresh.as_deref().unwrap()).unwrap(),
			"refresh-val"
		);

		let err = encrypt_tokens_with("access-val", Some("refresh-val"), |_| {
			Err(CryptoError::MissingKey)
		});
		assert!(matches!(err, Err(CryptoError::MissingKey)));

		let err = encrypt_tokens_with("access-val", Some("refresh-val"), |s| {
			if s == "refresh-val" {
				Err(CryptoError::EncryptionFailed("boom".into()))
			} else {
				cipher.encrypt(s)
			}
		});
		assert!(matches!(err, Err(CryptoError::EncryptionFailed(_))));
	}

	#[test]
	fn test_decrypt_stored_tokens_never_falls_back_to_ciphertext() {
		let cipher = CryptoCipher::from_bytes(&[0x55u8; ENCRYPTION_KEY_LEN]);
		let wrong_cipher = CryptoCipher::from_bytes(&[0x66u8; ENCRYPTION_KEY_LEN]);

		let valid_stored = StoredTokens {
			access_token: Some(cipher.encrypt("real-access").unwrap()),
			refresh_token: Some(cipher.encrypt("real-refresh").unwrap()),
			token_expiry: None,
			last_data_request: None,
		};
		let (access, refresh) =
			decrypt_stored_tokens_with("123", Some(&valid_stored), |s| cipher.decrypt(s))
				.expect("valid tokens should decrypt");
		assert_eq!(access.as_deref(), Some("real-access"));
		assert_eq!(refresh.as_deref(), Some("real-refresh"));

		let wrong_key_access = StoredTokens {
			access_token: Some(wrong_cipher.encrypt("real-access").unwrap()),
			refresh_token: Some(cipher.encrypt("real-refresh").unwrap()),
			token_expiry: None,
			last_data_request: None,
		};
		let err = decrypt_stored_tokens_with("123", Some(&wrong_key_access), |s| cipher.decrypt(s))
			.expect_err("corrupted access token must fail instead of returning ciphertext");
		assert!(matches!(err, TidalError::Authentication(_)));

		let wrong_key_refresh = StoredTokens {
			access_token: Some(cipher.encrypt("real-access").unwrap()),
			refresh_token: Some(wrong_cipher.encrypt("real-refresh").unwrap()),
			token_expiry: None,
			last_data_request: None,
		};
		let (access, refresh) =
			decrypt_stored_tokens_with("123", Some(&wrong_key_refresh), |s| cipher.decrypt(s))
				.expect("valid access token should succeed while dropping corrupted refresh token");
		assert_eq!(access.as_deref(), Some("real-access"));
		assert!(refresh.is_none());
	}
}
