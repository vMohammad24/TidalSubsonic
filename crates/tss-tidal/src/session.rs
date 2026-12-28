mod pages;

pub use pages::{CatalogPages, PageKey};

use crate::observability::{NoopTidalObserver, TidalObserver};
use crate::stack_buf::StackStr;
use crate::tidal::{
	config::{self, TidalCredentials},
	error::TidalError,
	event_batch::{
		self, CachedDeviceMetadata, ClientsResponse, DEFAULT_DEVICE_METADATA,
		DEVICE_METADATA_CACHE, DeviceMetadata, EVENT_BATCH_URL, MAX_EVENTS_PER_BATCH,
		PlaybackEvent, TokenClaims,
	},
	models::{AudioMode, JsonApiResponse, Quality, UserProfile, VideoQuality},
};
use crate::util::http_client_ref;
use chrono::Utc;
use reqwest::Method;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::mpsc::Sender;

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_MAX_HTTP_RETRIES: u32 = 3;
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(200);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

const HEADER_X_TIDAL_TOKEN: HeaderName = HeaderName::from_static("x-tidal-token");
const HEADER_X_TIDAL_CLIENT_VERSION: HeaderName = HeaderName::from_static("x-tidal-client-version");
const HEADER_X_TIDAL_SESSION_ID: HeaderName = HeaderName::from_static("x-tidal-sessionid");
const HEADER_VAL_USER_AGENT: HeaderValue = HeaderValue::from_static(config::CLIENT_USER_AGENT);
const HEADER_VAL_CLIENT_VERSION: HeaderValue = HeaderValue::from_static(config::TIDAL_VERSION);
const HEADER_VAL_ACCEPT_V2: HeaderValue = HeaderValue::from_static("application/vnd.tidal.v1+json");
const HEADER_VAL_ACCEPT_OPENAPI: HeaderValue = HeaderValue::from_static("application/vnd.api+json");
const HEADER_VAL_ACCEPT_JSON: HeaderValue = HeaderValue::from_static("application/json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum ApiVersion {
	#[default]
	V1,
	V2,
	OpenApi,
	Desktop,
	DesktopV2,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionOptions {
	pub quality: Option<Quality>,
	pub video_quality: Option<VideoQuality>,
	pub audio_mode: Option<AudioMode>,
	pub session_id: Option<String>,
	pub country_code: Option<String>,
	pub access_token: Option<String>,
	pub refresh_token: Option<String>,
	pub token_expiry: Option<u64>,
	#[serde(default)]
	pub request_timeout: Option<Duration>,
	#[serde(default)]
	pub max_http_retries: Option<u32>,
	#[serde(skip)]
	pub credentials: Option<TidalCredentials>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TokenResponse {
	pub access_token: String,
	pub refresh_token: Option<String>,
	pub token_type: String,
	pub expires_in: u64,
	pub user: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DeviceAuthorizationResponse {
	#[serde(rename = "deviceCode")]
	pub device_code: String,
	#[serde(rename = "userCode")]
	pub user_code: String,
	#[serde(rename = "verificationUri")]
	pub verification_uri: String,
	#[serde(rename = "verificationUriComplete")]
	pub verification_uri_complete: String,
	#[serde(rename = "expiresIn")]
	pub expires_in: u64,
	pub interval: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDeviceAuthorizationResponse {
	device_code: Option<String>,
	user_code: Option<String>,
	verification_uri: Option<String>,
	verification_uri_complete: Option<String>,
	expires_in: Option<u64>,
	interval: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct TokenUpdate {
	pub user_id: i64,
	pub access_token: String,
	pub refresh_token: Option<String>,
	pub token_expiry: Option<u64>,
}

#[derive(Default)]
struct CachedSessionHeaders {
	api_token_src: Option<String>,
	api_token_val: Option<HeaderValue>,
	access_token_src: Option<String>,
	bearer_val: Option<HeaderValue>,
	session_id_src: Option<String>,
	session_id_val: Option<HeaderValue>,
	country_code: Option<Arc<str>>,
}

impl CachedSessionHeaders {
	fn parse_header_value(raw: &str, label: &str) -> Result<HeaderValue, TidalError> {
		HeaderValue::from_str(raw).map_err(|_| {
			TidalError::Authentication(format!("Invalid HTTP header value for {label}"))
		})
	}

	fn parse_bearer_header(token: &str) -> Result<HeaderValue, TidalError> {
		let mut raw = String::with_capacity(7 + token.len());
		raw.push_str("Bearer ");
		raw.push_str(token);
		let mut val = HeaderValue::from_str(&raw).map_err(|_| {
			TidalError::Authentication("Invalid HTTP header value for Authorization".to_string())
		})?;
		val.set_sensitive(true);
		Ok(val)
	}

	fn get_or_update_country_code(&mut self, country_code: &str) -> Arc<str> {
		if let Some(ref cached) = self.country_code
			&& cached.as_ref() == country_code
		{
			return Arc::clone(cached);
		}
		let arc: Arc<str> = Arc::from(country_code);
		self.country_code = Some(Arc::clone(&arc));
		arc
	}

	fn get_or_update_api_token(&mut self, api_token: &str) -> Result<HeaderValue, TidalError> {
		if self.api_token_src.as_deref() == Some(api_token)
			&& let Some(ref val) = self.api_token_val
		{
			return Ok(val.clone());
		}
		let val = Self::parse_header_value(api_token, "X-Tidal-Token")?;
		self.api_token_src = Some(api_token.to_owned());
		self.api_token_val = Some(val.clone());
		Ok(val)
	}

	fn get_or_update_bearer(&mut self, access_token: &str) -> Result<HeaderValue, TidalError> {
		if self.access_token_src.as_deref() == Some(access_token)
			&& let Some(ref val) = self.bearer_val
		{
			return Ok(val.clone());
		}
		let val = Self::parse_bearer_header(access_token)?;
		self.access_token_src = Some(access_token.to_owned());
		self.bearer_val = Some(val.clone());
		Ok(val)
	}

	fn get_or_update_session_id(&mut self, session_id: &str) -> Result<HeaderValue, TidalError> {
		if self.session_id_src.as_deref() == Some(session_id)
			&& let Some(ref val) = self.session_id_val
		{
			return Ok(val.clone());
		}
		let mut val = Self::parse_header_value(session_id, "X-Tidal-SessionId")?;
		val.set_sensitive(true);
		self.session_id_src = Some(session_id.to_owned());
		self.session_id_val = Some(val.clone());
		Ok(val)
	}

	fn clear_auth(&mut self) {
		self.access_token_src = None;
		self.bearer_val = None;
		self.session_id_src = None;
		self.session_id_val = None;
	}
}

#[derive(Clone)]
pub struct Session {
	pub options: Arc<RwLock<SessionOptions>>,
	pub user_id: Option<i64>,
	pub token_update_tx: Option<Sender<TokenUpdate>>,
	observer: Arc<dyn TidalObserver>,
	pages: Option<Arc<dyn CatalogPages>>,
	refresh_lock: Arc<Mutex<()>>,
	header_cache: Arc<RwLock<CachedSessionHeaders>>,
	#[cfg(test)]
	api_base_url_override: Option<String>,
	#[cfg(test)]
	auth_base_url_override: Option<String>,
	#[cfg(test)]
	event_batch_url_override: Option<String>,
	#[cfg(test)]
	retry_base_backoff_override: Option<Duration>,
}

enum AuthHeader {
	OAuth(HeaderValue),
	SessionId(HeaderValue),
}

impl AuthHeader {
	fn is_oauth(&self) -> bool {
		matches!(self, Self::OAuth(_))
	}

	fn oauth_token_str(&self) -> Option<&str> {
		match self {
			Self::OAuth(val) => val.to_str().ok().and_then(|s| s.strip_prefix("Bearer ")),
			Self::SessionId(_) => None,
		}
	}
}

struct RequestSnapshot {
	request_timeout: Duration,
	max_retries: u32,
	api_token_header: HeaderValue,
	auth: AuthHeader,
	country_code: Arc<str>,
}

struct RequestObservation<'a> {
	observer: &'a dyn TidalObserver,
	api_version: &'static str,
	method: &'static str,
	started_at: std::time::Instant,
	finished: bool,
}

impl<'a> RequestObservation<'a> {
	fn new(
		observer: &'a dyn TidalObserver,
		api_version: &'static str,
		method: &'static str,
	) -> Self {
		observer.request_started(api_version, method);
		Self {
			observer,
			api_version,
			method,
			started_at: std::time::Instant::now(),
			finished: false,
		}
	}

	fn finish(mut self, outcome: &'static str) {
		self.observer.request_finished(
			self.api_version,
			self.method,
			outcome,
			self.started_at.elapsed().as_secs_f64(),
		);
		self.finished = true;
	}
}

impl Drop for RequestObservation<'_> {
	fn drop(&mut self) {
		if !self.finished {
			self.observer.request_finished(
				self.api_version,
				self.method,
				"cancelled",
				self.started_at.elapsed().as_secs_f64(),
			);
		}
	}
}

pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
	let value = headers
		.get(reqwest::header::RETRY_AFTER)?
		.to_str()
		.ok()?
		.trim();
	if value.as_bytes().iter().all(u8::is_ascii_digit) {
		return value.parse().ok().map(Duration::from_secs);
	}
	let deadline = httpdate::parse_http_date(value).ok()?;
	let now = std::time::SystemTime::now();
	let wait = deadline.duration_since(now).ok()?;
	Some(Duration::from_secs(
		wait.as_secs() + u64::from(wait.subsec_nanos() != 0),
	))
}

fn check_rate_limit(response: &reqwest::Response) -> Result<(), TidalError> {
	if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
		return Err(match parse_retry_after(response.headers()) {
			Some(delay) => TidalError::RateLimitAfter(delay.as_secs()),
			None => TidalError::RateLimit,
		});
	}
	Ok(())
}

fn compute_retry_delay(
	backoff: Duration,
	retry_after: Option<Duration>,
	jitter_unit: f64,
) -> Duration {
	let clamped = jitter_unit.clamp(0.0, 1.0);
	match retry_after {
		Some(ra) => {
			let max_jitter = (ra / 4).min(Duration::from_millis(250));
			ra.saturating_add(max_jitter.mul_f64(clamped))
		}
		None => {
			let max_jitter = backoff / 4;
			backoff.saturating_add(max_jitter.mul_f64(clamped))
		}
	}
}

fn random_jitter_unit() -> f64 {
	let bits = (uuid::Uuid::new_v4().as_u128() as u64) >> 11;
	(bits as f64) / ((1u64 << 53) as f64)
}

impl Session {
	pub fn new(options: SessionOptions, token_update_tx: Option<Sender<TokenUpdate>>) -> Self {
		Self {
			options: Arc::new(RwLock::new(SessionOptions {
				country_code: options.country_code.or_else(|| Some("US".to_string())),
				quality: options.quality.or(Some(Quality::HiRes)),
				video_quality: options.video_quality.or(Some(VideoQuality::High)),
				audio_mode: options.audio_mode.or(Some(AudioMode::DolbyAtmos)),
				request_timeout: options
					.request_timeout
					.filter(|d| !d.is_zero())
					.or(Some(DEFAULT_REQUEST_TIMEOUT)),
				max_http_retries: options.max_http_retries.or(Some(DEFAULT_MAX_HTTP_RETRIES)),
				..options
			})),
			user_id: None,
			token_update_tx,
			observer: Arc::new(NoopTidalObserver),
			pages: None,
			refresh_lock: Arc::new(Mutex::new(())),
			header_cache: Arc::new(RwLock::new(CachedSessionHeaders::default())),
			#[cfg(test)]
			api_base_url_override: None,
			#[cfg(test)]
			auth_base_url_override: None,
			#[cfg(test)]
			event_batch_url_override: None,
			#[cfg(test)]
			retry_base_backoff_override: None,
		}
	}

	pub fn with_observer(mut self, observer: Arc<dyn TidalObserver>) -> Self {
		self.observer = observer;
		self
	}

	pub fn with_credentials(self, credentials: TidalCredentials) -> Self {
		{
			let mut opts = self.options.write().unwrap_or_else(|e| e.into_inner());
			opts.credentials = Some(credentials);
			let mut cache = self.header_cache.write().unwrap_or_else(|e| e.into_inner());
			cache.api_token_src = None;
			cache.api_token_val = None;
		}
		self
	}

	pub fn update_tokens(
		&self,
		access_token: String,
		refresh_token: Option<String>,
		token_expiry: Option<u64>,
	) {
		let mut opts = self.options.write().unwrap_or_else(|e| e.into_inner());
		let mut cache = self.header_cache.write().unwrap_or_else(|e| e.into_inner());
		let _ = cache.get_or_update_bearer(&access_token);
		opts.access_token = Some(access_token);
		opts.refresh_token = refresh_token;
		opts.token_expiry = token_expiry;
	}

	pub fn clear_tokens(&self) {
		let mut opts = self.options.write().unwrap_or_else(|e| e.into_inner());
		let mut cache = self.header_cache.write().unwrap_or_else(|e| e.into_inner());
		opts.access_token = None;
		opts.refresh_token = None;
		opts.token_expiry = None;
		opts.session_id = None;
		cache.clear_auth();
	}

	pub fn request_timeout(&self) -> Duration {
		let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
		opts.request_timeout
			.filter(|d| !d.is_zero())
			.unwrap_or(DEFAULT_REQUEST_TIMEOUT)
	}

	pub fn max_http_retries(&self) -> u32 {
		let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
		opts.max_http_retries.unwrap_or(DEFAULT_MAX_HTTP_RETRIES)
	}

	pub fn country_code(&self) -> String {
		let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
		opts.country_code
			.clone()
			.unwrap_or_else(|| "US".to_string())
	}

	pub fn country_code_arc(&self) -> Arc<str> {
		let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
		let country_str = opts.country_code.as_deref().unwrap_or("US");
		{
			let cache = self.header_cache.read().unwrap_or_else(|e| e.into_inner());
			if let Some(ref cached) = cache.country_code
				&& cached.as_ref() == country_str
			{
				return Arc::clone(cached);
			}
		}
		let mut cache = self.header_cache.write().unwrap_or_else(|e| e.into_inner());
		cache.get_or_update_country_code(country_str)
	}

	#[cfg(test)]
	pub(crate) fn with_test_endpoints(
		mut self,
		api_base_url: impl Into<String>,
		auth_base_url: impl Into<String>,
	) -> Self {
		self.api_base_url_override = Some(api_base_url.into());
		self.auth_base_url_override = Some(auth_base_url.into());
		self
	}

	#[cfg(test)]
	pub(crate) fn with_test_retry_backoff(mut self, backoff: Duration) -> Self {
		self.retry_base_backoff_override = Some(backoff);
		self
	}

	fn initial_retry_backoff(&self) -> Duration {
		#[cfg(test)]
		if let Some(backoff) = self.retry_base_backoff_override {
			return backoff;
		}
		INITIAL_RETRY_BACKOFF
	}

	fn api_base_url(&self, api_version: ApiVersion) -> &str {
		#[cfg(test)]
		if let Some(ref base) = self.api_base_url_override {
			return base.as_str();
		}
		match api_version {
			ApiVersion::V2 => config::API_V2_URL,
			ApiVersion::OpenApi => config::OPENAPI_V2_URL,
			ApiVersion::Desktop => config::DESKTOP_V1_URL,
			ApiVersion::DesktopV2 => config::DESKTOP_V2_URL,
			ApiVersion::V1 => config::API_URL,
		}
	}

	fn auth_base_url(&self) -> &str {
		#[cfg(test)]
		if let Some(ref base) = self.auth_base_url_override {
			return base.as_str();
		}
		config::AUTH_URL
	}

	fn event_batch_url(&self) -> &str {
		#[cfg(test)]
		if let Some(ref base) = self.event_batch_url_override {
			return base.as_str();
		}
		EVENT_BATCH_URL
	}

	fn resolve_client_id(&self) -> Result<String, TidalError> {
		let configured = {
			let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
			opts.credentials
				.as_ref()
				.map(|c| c.client_id.trim())
				.filter(|v| !v.is_empty())
				.map(str::to_owned)
		};
		match configured {
			Some(client_id) => Ok(client_id),
			None => {
				config::client_id_from_env().map_err(|e| TidalError::Authentication(e.to_string()))
			}
		}
	}

	fn resolve_client_secret(&self) -> Result<String, TidalError> {
		let configured = {
			let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
			opts.credentials
				.as_ref()
				.map(|c| c.client_secret.trim())
				.filter(|v| !v.is_empty())
				.map(str::to_owned)
		};
		match configured {
			Some(secret) => Ok(secret),
			None => config::client_secret_from_env()
				.map_err(|e| TidalError::Authentication(e.to_string())),
		}
	}

	fn snapshot_request_context(&self) -> Result<RequestSnapshot, TidalError> {
		let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
		let access_token = opts.access_token.as_deref();
		let session_id = if access_token.is_none() {
			opts.session_id.as_deref()
		} else {
			None
		};
		if access_token.is_none() && session_id.is_none() {
			return Err(TidalError::Authentication(
				"Session is not valid. Please login first.".to_string(),
			));
		}

		let request_timeout = opts
			.request_timeout
			.filter(|d| !d.is_zero())
			.unwrap_or(DEFAULT_REQUEST_TIMEOUT);
		let max_retries = opts.max_http_retries.unwrap_or(DEFAULT_MAX_HTTP_RETRIES);
		let country_str = opts.country_code.as_deref().unwrap_or("US");

		let api_token_cow: Cow<'_, str> = match opts
			.credentials
			.as_ref()
			.map(|c| c.api_token.trim())
			.filter(|v| !v.is_empty())
		{
			Some(tok) => Cow::Borrowed(tok),
			None => Cow::Owned(
				config::api_token_from_env()
					.map_err(|e| TidalError::Authentication(e.to_string()))?,
			),
		};
		let api_token_str = api_token_cow.as_ref();

		{
			let cache = self.header_cache.read().unwrap_or_else(|e| e.into_inner());
			if cache.api_token_src.as_deref() == Some(api_token_str)
				&& let Some(ref api_token_header) = cache.api_token_val
				&& let Some(ref country_code) = cache.country_code
				&& country_code.as_ref() == country_str
			{
				let auth = match (access_token, session_id) {
					(Some(tok), _) if cache.access_token_src.as_deref() == Some(tok) => {
						cache.bearer_val.clone().map(AuthHeader::OAuth)
					}
					(None, Some(sid)) if cache.session_id_src.as_deref() == Some(sid) => {
						cache.session_id_val.clone().map(AuthHeader::SessionId)
					}
					_ => None,
				};
				if let Some(auth) = auth {
					return Ok(RequestSnapshot {
						request_timeout,
						max_retries,
						api_token_header: api_token_header.clone(),
						auth,
						country_code: Arc::clone(country_code),
					});
				}
			}
		}

		let mut cache = self.header_cache.write().unwrap_or_else(|e| e.into_inner());
		let api_token_header = cache.get_or_update_api_token(api_token_str)?;
		let country_code = cache.get_or_update_country_code(country_str);
		let auth = match (access_token, session_id) {
			(Some(tok), _) => AuthHeader::OAuth(cache.get_or_update_bearer(tok)?),
			(None, Some(sid)) => AuthHeader::SessionId(cache.get_or_update_session_id(sid)?),
			(None, None) => {
				return Err(TidalError::Authentication(
					"Session is not valid. Please login first.".to_string(),
				));
			}
		};

		Ok(RequestSnapshot {
			request_timeout,
			max_retries,
			api_token_header,
			auth,
			country_code,
		})
	}

	pub(crate) fn observe_cache_access(
		&self,
		cache: &'static str,
		result: &'static str,
		entries: u64,
	) {
		self.observer.cache_access(cache, result, entries);
	}

	pub(crate) fn observe_catalog_cache(&self, hits: u64, misses: u64, entries: u64) {
		self.observer.catalog_cache_accesses(hits, misses, entries);
	}

	pub async fn current_user_profile(&self) -> Result<UserProfile, TidalError> {
		let user = self
			.user_id
			.filter(|&id| id > 0)
			.ok_or_else(|| TidalError::Authentication("No linked Tidal account".into()))?;
		let response: JsonApiResponse<UserProfile> = self
			.request(Method::GET, "/users/me", None, None, ApiVersion::OpenApi)
			.await?;
		let data = response.data;
		if data.r#type != "users" || data.id.parse::<i64>() != Ok(user) {
			return Err(TidalError::Unexpected("Mismatched Tidal account".into()));
		}
		Ok(UserProfile {
			user_id: user,
			..data.attributes
		})
	}

	pub async fn device_authorization(&self) -> Result<DeviceAuthorizationResponse, TidalError> {
		let client_id = self.resolve_client_id()?;
		let request_timeout = self.request_timeout();
		let mut url_buf = StackStr::<128>::new();
		url_buf.push_str(self.auth_base_url());
		url_buf.push_str("/device_authorization");

		let response = tokio::time::timeout(
			request_timeout,
			http_client_ref()
				.post(url_buf.as_str())
				.timeout(request_timeout.saturating_add(Duration::from_secs(1)))
				.form(&[
					("client_id", client_id.as_str()),
					("scope", "r_usr w_usr r_sub"),
				])
				.send(),
		)
		.await
		.map_err(|_| TidalError::Unexpected("Device authorization request timed out".into()))??;

		check_rate_limit(&response)?;
		if !response.status().is_success() {
			let error_text = response.text().await.unwrap_or_default();
			return Err(TidalError::Authentication(error_text));
		}

		let body = response.bytes().await?;
		let data: RawDeviceAuthorizationResponse = serde_json::from_slice(&body)?;

		Ok(DeviceAuthorizationResponse {
			device_code: data.device_code.unwrap_or_default(),
			user_code: data.user_code.unwrap_or_default(),
			verification_uri: data.verification_uri.unwrap_or_default(),
			verification_uri_complete: data.verification_uri_complete.unwrap_or_default(),
			expires_in: data.expires_in.unwrap_or(300),
			interval: data.interval.unwrap_or(5),
		})
	}

	#[allow(clippy::too_many_arguments)]
	async fn send_request_inner<B: Serialize + ?Sized>(
		&self,
		method: Method,
		url: &str,
		api_version: ApiVersion,
		snapshot: &RequestSnapshot,
		query: Option<&[(&str, &str)]>,
		form: Option<&[(&str, String)]>,
		json: Option<&B>,
	) -> Result<reqwest::Response, TidalError> {
		let mut req = http_client_ref()
			.request(method, url)
			.timeout(
				snapshot
					.request_timeout
					.saturating_add(Duration::from_secs(1)),
			)
			.header(HEADER_X_TIDAL_TOKEN, snapshot.api_token_header.clone())
			.header(USER_AGENT, HEADER_VAL_USER_AGENT)
			.header(HEADER_X_TIDAL_CLIENT_VERSION, HEADER_VAL_CLIENT_VERSION);

		match &snapshot.auth {
			AuthHeader::OAuth(bearer) => {
				req = req.header(AUTHORIZATION, bearer.clone());

				if matches!(
					api_version,
					ApiVersion::V2 | ApiVersion::OpenApi | ApiVersion::Desktop
				) {
					let accept = match api_version {
						ApiVersion::V2 => HEADER_VAL_ACCEPT_V2,
						ApiVersion::OpenApi => HEADER_VAL_ACCEPT_OPENAPI,
						_ => HEADER_VAL_ACCEPT_JSON,
					};
					req = req.header(ACCEPT, accept);
				}
			}
			AuthHeader::SessionId(sid) => {
				req = req.header(HEADER_X_TIDAL_SESSION_ID, sid.clone());
			}
		}

		req = req.query(&[
			("countryCode", snapshot.country_code.as_ref()),
			("deviceType", "DESKTOP"),
			("locale", "en_US"),
			("platform", "DESKTOP"),
		]);

		if let Some(q) = query {
			req = req.query(q);
		}

		if let Some(form) = form {
			req = req.form(form);
		}

		if let Some(j) = json {
			if api_version == ApiVersion::OpenApi {
				req = req.header(reqwest::header::CONTENT_TYPE, HEADER_VAL_ACCEPT_OPENAPI);
			}
			req = req.json(j);
		}

		let res = req.send().await?;
		Ok(res)
	}

	pub async fn request<T: for<'de> Deserialize<'de>>(
		&self,
		method: Method,
		path: &str,
		query: Option<&[(&str, &str)]>,
		form: Option<&[(&str, String)]>,
		api_version: ApiVersion,
	) -> Result<T, TidalError> {
		self.request_observed::<T, ()>(method, path, query, form, None, api_version)
			.await
			.map(|(value, ..)| value)
	}

	pub(crate) async fn request_json<T: for<'de> Deserialize<'de>, B: Serialize + ?Sized>(
		&self,
		method: Method,
		path: &str,
		query: Option<&[(&str, &str)]>,
		json: &B,
		api_version: ApiVersion,
	) -> Result<T, TidalError> {
		self.request_observed(method, path, query, None, Some(json), api_version)
			.await
			.map(|(value, ..)| value)
	}

	pub async fn request_full<T: for<'de> Deserialize<'de>>(
		&self,
		method: Method,
		path: &str,
		query: Option<&[(&str, &str)]>,
		form: Option<&[(&str, String)]>,
		json: Option<serde_json::Value>,
		api_version: ApiVersion,
	) -> Result<T, TidalError> {
		self.request_observed(method, path, query, form, json.as_ref(), api_version)
			.await
			.map(|(value, ..)| value)
	}

	pub(crate) async fn request_observed<T: for<'de> Deserialize<'de>, B: Serialize + ?Sized>(
		&self,
		method: Method,
		path: &str,
		query: Option<&[(&str, &str)]>,
		form: Option<&[(&str, String)]>,
		json: Option<&B>,
		api_version: ApiVersion,
	) -> Result<(T, bytes::Bytes, Arc<str>), TidalError> {
		let observation = RequestObservation::new(
			self.observer.as_ref(),
			api_version.as_label(),
			method_label(&method),
		);
		let response = self
			.send_with_retries(method, path, query, form, json, api_version)
			.await;
		let result = response.and_then(|(body, country)| {
			let data = body.as_ref();
			let value = serde_json::from_slice(if data.is_empty() { b"null" } else { data })?;
			Ok((value, body, country))
		});
		let outcome = match &result {
			Ok(_) => "success",
			Err(TidalError::Authentication(_)) => "authentication_error",
			Err(TidalError::RateLimit | TidalError::RateLimitAfter(_)) => "rate_limited",
			Err(TidalError::ResourceNotFound(_, _)) => "not_found",
			Err(TidalError::PaymentRequired) => "payment_required",
			Err(TidalError::ApiError(_, _)) => "api_error",
			Err(_) => "transport_error",
		};
		observation.finish(outcome);
		result
	}

	async fn send_with_retries<B: Serialize + ?Sized>(
		&self,
		method: Method,
		path: &str,
		query: Option<&[(&str, &str)]>,
		form: Option<&[(&str, String)]>,
		json: Option<&B>,
		api_version: ApiVersion,
	) -> Result<(bytes::Bytes, Arc<str>), TidalError> {
		let mut url_buf = StackStr::<128>::new();
		url_buf.push_str(self.api_base_url(api_version));
		url_buf.push_str(path);
		let url = url_buf.as_str();

		let mut retries = 0u32;
		let mut backoff = self.initial_retry_backoff();
		let mut refreshed_token = false;

		loop {
			let snapshot = self.snapshot_request_context()?;
			let request_timeout = snapshot.request_timeout;
			let max_retries = if api_version == ApiVersion::OpenApi && !method.is_safe() {
				0
			} else {
				snapshot.max_retries
			};

			let request_fut = self.send_request_inner(
				method.clone(),
				url,
				api_version,
				&snapshot,
				query,
				form,
				json,
			);

			match tokio::time::timeout(request_timeout, request_fut).await {
				Ok(Ok(res)) => {
					let status = res.status();

					if status == reqwest::StatusCode::UNAUTHORIZED
						&& snapshot.auth.is_oauth()
						&& !refreshed_token
					{
						refreshed_token = true;
						self.refresh_access_token_for_failed(snapshot.auth.oauth_token_str())
							.await?;
						continue;
					}

					if (status == reqwest::StatusCode::TOO_MANY_REQUESTS
						|| status.is_server_error())
						&& retries < max_retries
					{
						retries += 1;
						let retry_after = parse_retry_after(res.headers());
						if retry_after.is_some_and(|delay| delay > MAX_RETRY_AFTER) {
							check_rate_limit(&res)?;
						}
						let retry_after = retry_after.map(|delay| delay.min(MAX_RETRY_AFTER));
						let delay = compute_retry_delay(backoff, retry_after, random_jitter_unit());
						tracing::warn!(
							status = status.as_u16(),
							retry = retries,
							max_retries,
							delay_ms = delay.as_millis() as u64,
							retry_after_secs = retry_after.map(|d| d.as_secs()),
							path = %path,
							"Retrying Tidal API request after transient response"
						);
						tokio::time::sleep(delay).await;
						backoff = backoff.saturating_mul(2);
						continue;
					}

					if !status.is_success() {
						if status == reqwest::StatusCode::UNAUTHORIZED {
							return Err(TidalError::Authentication(
								"Invalid or expired token".to_string(),
							));
						}
						if status == reqwest::StatusCode::NOT_FOUND {
							return Err(TidalError::ResourceNotFound(
								path.to_string(),
								"unknown".to_string(),
							));
						}
						check_rate_limit(&res)?;
						if status == reqwest::StatusCode::PAYMENT_REQUIRED {
							return Err(TidalError::PaymentRequired);
						}

						let text = res.text().await.unwrap_or_default();
						return Err(TidalError::ApiError(status.as_u16(), text));
					}

					return Ok((res.bytes().await?, snapshot.country_code));
				}
				Ok(Err(TidalError::Http(err))) if err.is_timeout() => {
					if retries < max_retries {
						retries += 1;
						let delay = compute_retry_delay(backoff, None, random_jitter_unit());
						tracing::warn!(
							retry = retries,
							max_retries,
							delay_ms = delay.as_millis() as u64,
							path = %path,
							"Retrying Tidal API request after HTTP timeout"
						);
						tokio::time::sleep(delay).await;
						backoff = backoff.saturating_mul(2);
						continue;
					}
					return Err(TidalError::Unexpected("Upstream request timed out".into()));
				}
				Ok(Err(e)) => return Err(e),
				Err(_) => {
					if retries < max_retries {
						retries += 1;
						let delay = compute_retry_delay(backoff, None, random_jitter_unit());
						tracing::warn!(
							retry = retries,
							max_retries,
							delay_ms = delay.as_millis() as u64,
							path = %path,
							"Retrying Tidal API request after timeout"
						);
						tokio::time::sleep(delay).await;
						backoff = backoff.saturating_mul(2);
						continue;
					}
					return Err(TidalError::Unexpected("Upstream request timed out".into()));
				}
			}
		}
	}

	async fn refresh_access_token_for_failed(
		&self,
		failed_access_token: Option<&str>,
	) -> Result<(), TidalError> {
		let _guard = self.refresh_lock.lock().await;

		{
			let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
			if let Some(current_token) = opts.access_token.as_deref()
				&& Some(current_token) != failed_access_token
			{
				tracing::debug!(
					"Skipping redundant OAuth token refresh; access token already updated"
				);
				return Ok(());
			}
		}

		let result = self.refresh_access_token_inner().await;
		self.observer
			.auth_refresh_finished(if result.is_ok() { "success" } else { "error" });
		result.map(|_| ())
	}

	pub async fn refresh_access_token(&self) -> Result<TokenResponse, TidalError> {
		let _guard = self.refresh_lock.lock().await;
		let result = self.refresh_access_token_inner().await;
		self.observer
			.auth_refresh_finished(if result.is_ok() { "success" } else { "error" });
		result
	}

	async fn refresh_access_token_inner(&self) -> Result<TokenResponse, TidalError> {
		let (refresh_token, request_timeout) = {
			let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
			let refresh = match &opts.refresh_token {
				Some(t) => t.clone(),
				None => {
					return Err(TidalError::Authentication(
						"No refresh token available".to_string(),
					));
				}
			};
			let timeout = opts
				.request_timeout
				.filter(|d| !d.is_zero())
				.unwrap_or(DEFAULT_REQUEST_TIMEOUT);
			(refresh, timeout)
		};
		let client_id = self.resolve_client_id()?;
		let client_secret = self.resolve_client_secret()?;

		let form = [
			("client_id", client_id.as_str()),
			("client_secret", client_secret.as_str()),
			("refresh_token", refresh_token.as_str()),
			("grant_type", "refresh_token"),
		];

		let mut url_buf = StackStr::<128>::new();
		url_buf.push_str(self.auth_base_url());
		url_buf.push_str("/token");

		let response = tokio::time::timeout(
			request_timeout,
			http_client_ref()
				.post(url_buf.as_str())
				.timeout(request_timeout.saturating_add(Duration::from_secs(1)))
				.form(&form)
				.send(),
		)
		.await
		.map_err(|_| {
			tracing::warn!("OAuth token refresh timed out; preserving stored tokens");
			TidalError::Unexpected("Token refresh request timed out".into())
		})?
		.map_err(|err| {
			tracing::warn!(
				error = %err,
				"OAuth token refresh transport error; preserving stored tokens"
			);
			TidalError::Http(err)
		})?;

		check_rate_limit(&response)?;
		let status = response.status();
		let body = tokio::time::timeout(request_timeout, response.bytes())
			.await
			.map_err(|_| {
				tracing::warn!("OAuth token refresh body read timed out; preserving stored tokens");
				TidalError::Unexpected("Token refresh response timed out".into())
			})?
			.map_err(|err| {
				tracing::warn!(
					error = %err,
					"OAuth token refresh body read failed; preserving stored tokens"
				);
				TidalError::Http(err)
			})?;

		if !status.is_success() {
			let text = String::from_utf8_lossy(&body).into_owned();
			if status == reqwest::StatusCode::BAD_REQUEST
				|| status == reqwest::StatusCode::UNAUTHORIZED
			{
				tracing::warn!(
					status = status.as_u16(),
					"OAuth refresh rejected definitively; clearing stored session tokens"
				);
				self.clear_tokens();
				return Err(TidalError::Authentication(format!(
					"Failed to refresh token: {}",
					text
				)));
			}

			tracing::warn!(
				status = status.as_u16(),
				"Transient OAuth token refresh failure; preserving stored session tokens"
			);
			return Err(TidalError::ApiError(status.as_u16(), text));
		}

		let token_resp: TokenResponse = serde_json::from_slice(&body)?;
		let now = Utc::now().timestamp() as u64;
		let new_expiry = now + token_resp.expires_in;

		let pending_update = {
			let mut opts = self.options.write().unwrap_or_else(|e| e.into_inner());
			let mut cache = self.header_cache.write().unwrap_or_else(|e| e.into_inner());
			let _ = cache.get_or_update_bearer(&token_resp.access_token);
			opts.access_token = Some(token_resp.access_token.clone());

			if let Some(ref new_refresh) = token_resp.refresh_token {
				opts.refresh_token = Some(new_refresh.clone());
			}

			opts.token_expiry = Some(new_expiry);

			match (self.user_id, &self.token_update_tx) {
				(Some(user_id), Some(_)) => Some(TokenUpdate {
					user_id,
					access_token: token_resp.access_token.clone(),
					refresh_token: opts.refresh_token.clone(),
					token_expiry: Some(new_expiry),
				}),
				_ => None,
			}
		};

		if let Some(update) = pending_update
			&& let Some(tx) = &self.token_update_tx
		{
			let _ = tx.send(update).await;
		}

		Ok(token_resp)
	}

	pub async fn poll_device_authorization(
		&mut self,
		device_code: &str,
	) -> Result<TokenResponse, TidalError> {
		let client_id = self.resolve_client_id()?;
		let request_timeout = self.request_timeout();
		let form = [
			("client_id", client_id.as_str()),
			("device_code", device_code),
			("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
			("scope", "r_usr w_usr"),
		];

		let mut url_buf = StackStr::<128>::new();
		url_buf.push_str(self.auth_base_url());
		url_buf.push_str("/token");

		let response = tokio::time::timeout(
			request_timeout,
			http_client_ref()
				.post(url_buf.as_str())
				.timeout(request_timeout.saturating_add(Duration::from_secs(1)))
				.form(&form)
				.send(),
		)
		.await
		.map_err(|_| TidalError::Unexpected("Device auth poll timed out".into()))??;

		check_rate_limit(&response)?;
		let status = response.status();
		let body = response.bytes().await.unwrap_or_default();

		if !status.is_success() {
			let text = String::from_utf8_lossy(&body);
			if text.contains("authorization_pending") {
				return Err(TidalError::Authentication("authorization_pending".into()));
			} else if text.contains("expired_token") {
				return Err(TidalError::Authentication("expired_token".into()));
			} else if text.contains("access_denied") {
				return Err(TidalError::Authentication("access_denied".into()));
			}
			return Err(TidalError::Authentication(text.into_owned()));
		}

		let token_resp: TokenResponse = serde_json::from_slice(&body)?;
		let now = Utc::now().timestamp() as u64;

		self.update_tokens(
			token_resp.access_token.clone(),
			token_resp.refresh_token.clone(),
			Some(now + token_resp.expires_in),
		);

		if let Some(user_val) = &token_resp.user
			&& let Some(id) = user_val.get("userId").and_then(|v| v.as_i64())
		{
			self.user_id = Some(id);
		}

		Ok(token_resp)
	}

	async fn resolve_device_metadata(&self, claims: &TokenClaims) -> Arc<DeviceMetadata> {
		let Some(user_id) = self
			.user_id
			.or_else(|| claims.uid.and_then(|u| i64::try_from(u).ok()))
		else {
			return Arc::clone(&DEFAULT_DEVICE_METADATA);
		};

		let cache_key = (user_id, claims.cid);
		if let Some(cached) = DEVICE_METADATA_CACHE.get(&cache_key).await {
			return cached.metadata;
		}

		let mut path_buf = StackStr::<64>::new();
		path_buf.push_str("/users/");
		path_buf.push_i64(user_id);
		path_buf.push_str("/clients");

		let entry = match self
			.request::<ClientsResponse>(Method::GET, path_buf.as_str(), None, None, ApiVersion::V1)
			.await
		{
			Ok(resp) => CachedDeviceMetadata {
				metadata: Arc::new(event_batch::device_metadata_from_clients(
					resp.as_slice(),
					claims.cid,
				)),
				from_api: true,
			},
			Err(_) => CachedDeviceMetadata {
				metadata: Arc::clone(&DEFAULT_DEVICE_METADATA),
				from_api: false,
			},
		};

		let metadata = Arc::clone(&entry.metadata);
		DEVICE_METADATA_CACHE.insert(cache_key, entry).await;
		metadata
	}

	fn current_oauth_bearer(&self) -> Result<HeaderValue, TidalError> {
		let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
		let tok = opts.access_token.as_deref().ok_or_else(|| {
			TidalError::Authentication("OAuth token required for event batch.".to_string())
		})?;
		{
			let cache = self.header_cache.read().unwrap_or_else(|e| e.into_inner());
			if cache.access_token_src.as_deref() == Some(tok)
				&& let Some(ref val) = cache.bearer_val
			{
				return Ok(val.clone());
			}
		}
		let mut cache = self.header_cache.write().unwrap_or_else(|e| e.into_inner());
		cache.get_or_update_bearer(tok)
	}

	pub async fn send_event_batch(&self, events: &[PlaybackEvent]) -> Result<(), TidalError> {
		if events.is_empty() {
			return Ok(());
		}

		let client_id = self.resolve_client_id()?;
		let request_timeout = self.request_timeout();
		let mut last_device: Option<Arc<DeviceMetadata>> = None;
		let mut last_status = 0u16;
		let result: Result<(), TidalError> = async {
			let mut bearer = self.current_oauth_bearer()?;
			let access_token = bearer
				.to_str()
				.ok()
				.and_then(|s| s.strip_prefix("Bearer "))
				.ok_or_else(|| {
					TidalError::Authentication("OAuth token required for event batch.".to_string())
				})?;
			let mut claims = event_batch::extract_token_claims(access_token);
			let mut device = self.resolve_device_metadata(&claims).await;
			last_device = Some(Arc::clone(&device));

			for chunk in events.chunks(MAX_EVENTS_PER_BATCH) {
				let mut refreshed = false;
				loop {
					let token_str = bearer
						.to_str()
						.ok()
						.and_then(|s| s.strip_prefix("Bearer "))
						.ok_or_else(|| {
							TidalError::Authentication(
								"OAuth token required for event batch.".to_string(),
							)
						})?;
					let batch = event_batch::build_batch_form(
						chunk,
						&client_id,
						token_str,
						&claims,
						Utc::now().timestamp_millis(),
						device.as_ref(),
					);
					let form_pairs = batch.as_pairs();

					let response = tokio::time::timeout(
						request_timeout,
						http_client_ref()
							.post(self.event_batch_url())
							.timeout(request_timeout.saturating_add(Duration::from_secs(1)))
							.header(AUTHORIZATION, bearer.clone())
							.form(&form_pairs)
							.send(),
					)
					.await
					.map_err(|_| {
						TidalError::Unexpected("Event batch request timed out".into())
					})??;

					let status = response.status();
					last_status = status.as_u16();
					check_rate_limit(&response)?;
					let body = response.text().await.unwrap_or_default();

					if status == reqwest::StatusCode::UNAUTHORIZED
						|| status == reqwest::StatusCode::FORBIDDEN
					{
						if !refreshed {
							refreshed = true;
							let failed_tok =
								bearer.to_str().ok().and_then(|s| s.strip_prefix("Bearer "));
							self.refresh_access_token_for_failed(failed_tok).await?;
							bearer = self.current_oauth_bearer()?;
							let fresh_tok = bearer
								.to_str()
								.ok()
								.and_then(|s| s.strip_prefix("Bearer "))
								.unwrap_or("");
							claims = event_batch::extract_token_claims(fresh_tok);
							device = self.resolve_device_metadata(&claims).await;
							last_device = Some(Arc::clone(&device));
							continue;
						}
						return Err(TidalError::Authentication(format!(
							"Event batch auth failed with status {last_status}"
						)));
					}

					if !status.is_success() || body.contains("<BatchResultErrorEntry") {
						return Err(TidalError::ApiError(last_status, body));
					}

					break;
				}
			}

			Ok(())
		}
		.await;

		let log_device = last_device
			.as_deref()
			.unwrap_or(DEFAULT_DEVICE_METADATA.as_ref());

		match &result {
			Ok(()) => {
				tracing::debug!(
					count = events.len(),
					status = last_status,
					device_model = %log_device.model,
					device_vendor = %log_device.vendor,
					"Tidal event batch succeeded"
				);
			}
			Err(error) => {
				tracing::warn!(
					count = events.len(),
					status = last_status,
					device_model = %log_device.model,
					device_vendor = %log_device.vendor,
					%error,
					"Tidal event batch failed"
				);
			}
		}

		result
	}
}

impl ApiVersion {
	fn as_label(self) -> &'static str {
		match self {
			Self::V1 => "v1",
			Self::V2 => "v2",
			Self::OpenApi => "openapi",
			Self::Desktop => "desktop_v1",
			Self::DesktopV2 => "desktop_v2",
		}
	}
}

fn method_label(method: &Method) -> &'static str {
	match *method {
		Method::GET => "GET",
		Method::POST => "POST",
		Method::PUT => "PUT",
		Method::DELETE => "DELETE",
		Method::PATCH => "PATCH",
		_ => "OTHER",
	}
}

#[cfg(test)]
pub(crate) mod test_http {
	use std::collections::HashMap;
	use std::future::Future;
	use std::pin::Pin;
	use std::sync::Arc;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	use tokio::net::TcpListener;

	#[derive(Debug, Clone)]
	pub(crate) struct MockRequest {
		pub method: String,
		pub path: String,
		pub headers: HashMap<String, String>,
		pub body: String,
	}

	#[derive(Debug, Clone)]
	pub(crate) struct MockResponse {
		pub status: u16,
		pub headers: Vec<(String, String)>,
		pub body: String,
	}

	impl MockResponse {
		pub(crate) fn json(status: u16, body: impl Into<String>) -> Self {
			Self {
				status,
				headers: vec![("Content-Type".to_string(), "application/json".to_string())],
				body: body.into(),
			}
		}

		pub(crate) fn with_header(
			mut self,
			name: impl Into<String>,
			value: impl Into<String>,
		) -> Self {
			self.headers.push((name.into(), value.into()));
			self
		}
	}

	pub(crate) struct MockServer {
		pub base_url: String,
		handle: tokio::task::JoinHandle<()>,
	}

	impl Drop for MockServer {
		fn drop(&mut self) {
			self.handle.abort();
		}
	}

	type BoxHandler = Arc<
		dyn Fn(MockRequest) -> Pin<Box<dyn Future<Output = MockResponse> + Send>> + Send + Sync,
	>;

	impl MockServer {
		pub(crate) async fn start<F, Fut>(handler: F) -> Self
		where
			F: Fn(MockRequest) -> Fut + Send + Sync + 'static,
			Fut: Future<Output = MockResponse> + Send + 'static,
		{
			let listener = TcpListener::bind("127.0.0.1:0")
				.await
				.expect("bind mock HTTP listener");
			let addr = listener.local_addr().expect("mock listener local_addr");
			let handler: BoxHandler = Arc::new(move |req| Box::pin(handler(req)));

			let handle = tokio::spawn(async move {
				loop {
					let Ok((mut stream, _)) = listener.accept().await else {
						break;
					};
					let handler = Arc::clone(&handler);
					tokio::spawn(async move {
						let mut buf = Vec::with_capacity(1024);
						let mut tmp = [0u8; 1024];
						let header_end = loop {
							let Ok(n) = stream.read(&mut tmp).await else {
								return;
							};
							if n == 0 {
								return;
							}
							buf.extend_from_slice(&tmp[..n]);
							if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
								break pos + 4;
							}
						};

						let header_str = String::from_utf8_lossy(&buf[..header_end]);
						let mut lines = header_str.split("\r\n");
						let request_line = lines.next().unwrap_or_default();
						let mut parts = request_line.split_whitespace();
						let method = parts.next().unwrap_or_default().to_string();
						let path = parts.next().unwrap_or_default().to_string();

						let mut headers = HashMap::new();
						let mut content_length: usize = 0;
						for line in lines {
							if let Some((k, v)) = line.split_once(':') {
								let key = k.trim().to_ascii_lowercase();
								let val = v.trim().to_string();
								if key == "content-length" {
									content_length = val.parse().unwrap_or(0);
								}
								headers.insert(key, val);
							}
						}

						while buf.len() < header_end + content_length {
							let Ok(n) = stream.read(&mut tmp).await else {
								break;
							};
							if n == 0 {
								break;
							}
							buf.extend_from_slice(&tmp[..n]);
						}

						let body_end = (header_end + content_length).min(buf.len());
						let body = String::from_utf8_lossy(&buf[header_end..body_end]).to_string();

						let resp = handler(MockRequest {
							method,
							path,
							headers,
							body,
						})
						.await;

						let mut raw = format!(
							"HTTP/1.1 {} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
							resp.status,
							resp.body.len()
						);
						for (k, v) in resp.headers {
							raw.push_str(&format!("{k}: {v}\r\n"));
						}
						raw.push_str("\r\n");
						raw.push_str(&resp.body);
						let _ = stream.write_all(raw.as_bytes()).await;
						let _ = stream.flush().await;
					});
				}
			});

			Self {
				base_url: format!("http://{addr}"),
				handle,
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::test_http::{MockRequest, MockResponse, MockServer};
	use super::*;
	use std::sync::atomic::{AtomicUsize, Ordering};

	struct CountingObserver {
		refresh_successes: AtomicUsize,
		refresh_errors: AtomicUsize,
	}

	impl CountingObserver {
		fn new() -> Self {
			Self {
				refresh_successes: AtomicUsize::new(0),
				refresh_errors: AtomicUsize::new(0),
			}
		}
	}

	impl TidalObserver for CountingObserver {
		fn auth_refresh_finished(&self, outcome: &'static str) {
			if outcome == "success" {
				self.refresh_successes.fetch_add(1, Ordering::SeqCst);
			} else {
				self.refresh_errors.fetch_add(1, Ordering::SeqCst);
			}
		}
	}

	fn test_credentials() -> TidalCredentials {
		TidalCredentials::new("test-api-token", "test-client-id", "test-client-secret")
	}

	#[tokio::test]
	async fn public_profile_requires_the_authenticated_account() {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/users/me?"));
			assert_eq!(req.headers["accept"], "application/vnd.api+json");
			MockResponse::json(
				200,
				r#"{"data":{"type":"users","id":"73",
				"attributes":{"firstName":"Test","country":"GB"}}}"#,
			)
		})
		.await;
		let mut session = Session::new(
			SessionOptions {
				access_token: Some("test".into()),
				credentials: Some(test_credentials()),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone());
		assert!(session.current_user_profile().await.is_err());
		session.user_id = Some(72);
		assert!(session.current_user_profile().await.is_err());
		session.user_id = Some(73);
		let profile = session
			.current_user_profile()
			.await
			.expect("matching account");
		assert_eq!(profile.user_id, 73);
		assert_eq!(profile.first_name.as_deref(), Some("Test"));
		assert_eq!(profile.country_code.as_deref(), Some("GB"));
	}

	#[tokio::test]
	async fn openapi_writes_use_json_api_and_never_replay_transient_failures() {
		let attempts = Arc::new(AtomicUsize::new(0));
		let count = Arc::clone(&attempts);
		let server = MockServer::start(move |request| {
			count.fetch_add(1, Ordering::SeqCst);
			async move {
				for header in ["accept", "content-type"] {
					assert_eq!(
						request.headers.get(header).map(String::as_str),
						Some("application/vnd.api+json")
					);
				}
				assert_eq!(request.body, r#"{"data":[]}"#);
				match request.method.as_str() {
					"POST" => MockResponse::json(503, "{}"),
					"PATCH" => MockResponse::json(429, "{}").with_header("Retry-After", "7"),
					"DELETE" => MockResponse::json(204, ""),
					_ => MockResponse::json(405, "{}"),
				}
			}
		})
		.await;
		let session = Session::new(
			SessionOptions {
				access_token: Some("test".into()),
				credentials: Some(test_credentials()),
				max_http_retries: Some(2),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone())
		.with_test_retry_backoff(Duration::from_millis(1));
		let body = serde_json::json!({"data":[]});
		let send = |method| {
			session.request_json::<Option<String>, _>(
				method,
				"/playlists/x/relationships/items",
				None,
				&body,
				ApiVersion::OpenApi,
			)
		};
		assert!(matches!(
			send(Method::POST).await,
			Err(TidalError::ApiError(503, _))
		));
		assert!(matches!(
			send(Method::PATCH).await,
			Err(TidalError::RateLimitAfter(7))
		));
		assert!(matches!(send(Method::DELETE).await, Ok(None)));
		assert_eq!(attempts.load(Ordering::SeqCst), 3);
	}

	#[test]
	fn test_parse_retry_after_and_jitter() {
		let mut headers = reqwest::header::HeaderMap::new();
		assert_eq!(parse_retry_after(&headers), None);

		headers.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
		assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(5)));

		headers.insert(reqwest::header::RETRY_AFTER, " 0 ".parse().unwrap());
		assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(0)));

		headers.insert(reqwest::header::RETRY_AFTER, "9999".parse().unwrap());
		assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(9999)));

		headers.insert(
			reqwest::header::RETRY_AFTER,
			"Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
		);
		assert_eq!(parse_retry_after(&headers), None);

		let future =
			httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(90));
		headers.insert(reqwest::header::RETRY_AFTER, future.parse().unwrap());
		assert!(matches!(
			parse_retry_after(&headers).map(|d| d.as_secs()),
			Some(89..=90)
		));
		for invalid in ["-1", "+1", "invalid", "1.5"] {
			headers.insert(reqwest::header::RETRY_AFTER, invalid.parse().unwrap());
			assert_eq!(parse_retry_after(&headers), None);
		}

		let backoff = Duration::from_millis(200);
		assert_eq!(compute_retry_delay(backoff, None, 0.0), backoff);
		assert_eq!(
			compute_retry_delay(backoff, None, 1.0),
			Duration::from_millis(250)
		);

		let ra = Duration::from_secs(2);
		assert_eq!(compute_retry_delay(backoff, Some(ra), 0.0), ra);
		assert_eq!(
			compute_retry_delay(backoff, Some(ra), 1.0),
			Duration::from_millis(2250)
		);
	}

	#[tokio::test]
	async fn test_concurrent_401_deduplicates_token_refresh() {
		let refresh_calls = Arc::new(AtomicUsize::new(0));
		let refresh_calls_srv = Arc::clone(&refresh_calls);

		let server = MockServer::start(move |req: MockRequest| {
			let refresh_calls = Arc::clone(&refresh_calls_srv);
			async move {
				if req.path == "/token" {
					assert_eq!(req.method, "POST");
					assert!(req.body.contains("grant_type=refresh_token"));
					assert!(req.body.contains("client_id=test-client-id"));
					assert!(req.body.contains("client_secret=test-client-secret"));
					refresh_calls.fetch_add(1, Ordering::SeqCst);
					tokio::time::sleep(Duration::from_millis(50)).await;
					return MockResponse::json(
						200,
						r#"{"access_token":"fresh_token","refresh_token":"fresh_refresh","token_type":"Bearer","expires_in":3600}"#,
					);
				}

				assert_eq!(req.method, "GET");
				assert_eq!(
					req.headers.get("x-tidal-token").map(String::as_str),
					Some("test-api-token")
				);
				if req.headers.get("authorization").map(String::as_str)
					== Some("Bearer fresh_token")
				{
					MockResponse::json(200, r#"{"ok":true}"#)
				} else {
					MockResponse::json(401, r#"{"status":401}"#)
				}
			}
		})
		.await;

		let (tx, mut rx) = tokio::sync::mpsc::channel(8);
		let observer = Arc::new(CountingObserver::new());
		let mut session = Session::new(
			SessionOptions {
				access_token: Some("stale_token".to_string()),
				refresh_token: Some("initial_refresh".to_string()),
				token_expiry: Some(100),
				credentials: Some(test_credentials()),
				request_timeout: Some(Duration::from_secs(5)),
				max_http_retries: Some(1),
				..Default::default()
			},
			Some(tx),
		)
		.with_observer(Arc::clone(&observer) as Arc<dyn TidalObserver>)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone())
		.with_test_retry_backoff(Duration::from_millis(5));
		session.user_id = Some(42);
		let session = Arc::new(session);

		let mut handles = Vec::new();
		for _ in 0..8 {
			let s = Arc::clone(&session);
			handles.push(tokio::spawn(async move {
				s.request::<serde_json::Value>(Method::GET, "/tracks/1", None, None, ApiVersion::V1)
					.await
			}));
		}

		for handle in handles {
			let body = handle
				.await
				.expect("task join")
				.expect("request should succeed after single refresh");
			assert_eq!(body["ok"], true);
		}

		assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
		assert_eq!(observer.refresh_successes.load(Ordering::SeqCst), 1);
		assert_eq!(observer.refresh_errors.load(Ordering::SeqCst), 0);

		let update = rx.try_recv().expect("expected persisted TokenUpdate");
		assert_eq!(update.user_id, 42);
		assert_eq!(update.access_token, "fresh_token");
		assert_eq!(update.refresh_token.as_deref(), Some("fresh_refresh"));
		assert!(rx.try_recv().is_err(), "expected exactly one TokenUpdate");
	}

	#[tokio::test]
	async fn test_refresh_preserves_tokens_on_transient_errors() {
		for status in [429u16, 500, 502, 503] {
			let server = MockServer::start(move |_req: MockRequest| async move {
				MockResponse::json(status, r#"{"error":"temporary_failure"}"#)
			})
			.await;

			let session = Session::new(
				SessionOptions {
					access_token: Some("keep_access".to_string()),
					refresh_token: Some("keep_refresh".to_string()),
					token_expiry: Some(12345),
					session_id: Some("keep_sid".to_string()),
					credentials: Some(test_credentials()),
					request_timeout: Some(Duration::from_secs(2)),
					..Default::default()
				},
				None,
			)
			.with_test_endpoints(server.base_url.clone(), server.base_url.clone());

			let err = session
				.refresh_access_token()
				.await
				.expect_err("transient refresh should fail");
			if status == 429 {
				assert!(matches!(err, TidalError::RateLimit));
			} else {
				assert!(matches!(err, TidalError::ApiError(code, _) if code == status));
			}

			let opts = session.options.read().unwrap();
			assert_eq!(opts.access_token.as_deref(), Some("keep_access"));
			assert_eq!(opts.refresh_token.as_deref(), Some("keep_refresh"));
			assert_eq!(opts.token_expiry, Some(12345));
			assert_eq!(opts.session_id.as_deref(), Some("keep_sid"));
		}

		let slow_server = MockServer::start(move |_req: MockRequest| async move {
			tokio::time::sleep(Duration::from_millis(300)).await;
			MockResponse::json(
				200,
				r#"{"access_token":"too_late","token_type":"Bearer","expires_in":10}"#,
			)
		})
		.await;

		let session = Session::new(
			SessionOptions {
				access_token: Some("keep_access".to_string()),
				refresh_token: Some("keep_refresh".to_string()),
				token_expiry: Some(12345),
				session_id: Some("keep_sid".to_string()),
				credentials: Some(test_credentials()),
				request_timeout: Some(Duration::from_millis(60)),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(slow_server.base_url.clone(), slow_server.base_url.clone());

		let err = session
			.refresh_access_token()
			.await
			.expect_err("timed-out refresh should fail");
		assert!(matches!(err, TidalError::Unexpected(_)));

		{
			let opts = session.options.read().unwrap();
			assert_eq!(opts.access_token.as_deref(), Some("keep_access"));
			assert_eq!(opts.refresh_token.as_deref(), Some("keep_refresh"));
			assert_eq!(opts.token_expiry, Some(12345));
			assert_eq!(opts.session_id.as_deref(), Some("keep_sid"));
		}

		let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let dead_addr = dead_listener.local_addr().unwrap();
		drop(dead_listener);
		let dead_url = format!("http://{dead_addr}");
		let transport_session = Session::new(
			SessionOptions {
				access_token: Some("keep_access".to_string()),
				refresh_token: Some("keep_refresh".to_string()),
				token_expiry: Some(12345),
				session_id: Some("keep_sid".to_string()),
				credentials: Some(test_credentials()),
				request_timeout: Some(Duration::from_secs(2)),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(dead_url.clone(), dead_url);

		let err = transport_session
			.refresh_access_token()
			.await
			.expect_err("transport error refresh should fail");
		assert!(matches!(err, TidalError::Http(_)));

		let opts = transport_session.options.read().unwrap();
		assert_eq!(opts.access_token.as_deref(), Some("keep_access"));
		assert_eq!(opts.refresh_token.as_deref(), Some("keep_refresh"));
		assert_eq!(opts.token_expiry, Some(12345));
		assert_eq!(opts.session_id.as_deref(), Some("keep_sid"));
	}

	#[tokio::test]
	async fn test_refresh_clears_tokens_on_definitive_oauth_invalidation() {
		for status in [400u16, 401] {
			let server = MockServer::start(move |_req: MockRequest| async move {
				MockResponse::json(status, r#"{"error":"invalid_grant"}"#)
			})
			.await;

			let session = Session::new(
				SessionOptions {
					access_token: Some("doomed_access".to_string()),
					refresh_token: Some("doomed_refresh".to_string()),
					token_expiry: Some(12345),
					session_id: Some("doomed_sid".to_string()),
					credentials: Some(test_credentials()),
					request_timeout: Some(Duration::from_secs(2)),
					..Default::default()
				},
				None,
			)
			.with_test_endpoints(server.base_url.clone(), server.base_url.clone());

			let err = session
				.refresh_access_token()
				.await
				.expect_err("400/401 refresh should fail");
			assert!(matches!(err, TidalError::Authentication(_)));

			let opts = session.options.read().unwrap();
			assert!(opts.access_token.is_none());
			assert!(opts.refresh_token.is_none());
			assert!(opts.token_expiry.is_none());
			assert!(opts.session_id.is_none());
		}
	}

	#[tokio::test]
	async fn retry_after_survives_disabled_retries_and_oauth_refresh() {
		let server = MockServer::start(|_| async {
			MockResponse::json(429, "").with_header("Retry-After", "123")
		})
		.await;
		let session = Session::new(
			SessionOptions {
				access_token: Some("token".into()),
				refresh_token: Some("refresh".into()),
				credentials: Some(test_credentials()),
				max_http_retries: Some(0),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone());
		let result: Result<serde_json::Value, _> = session
			.request(Method::GET, "/albums/2", None, None, ApiVersion::V1)
			.await;
		assert!(matches!(result, Err(TidalError::RateLimitAfter(123))));
		assert!(matches!(
			session.refresh_access_token().await,
			Err(TidalError::RateLimitAfter(123))
		));
	}

	#[tokio::test]
	async fn test_retries_respect_configured_max_retries_and_retry_after() {
		let attempts = Arc::new(AtomicUsize::new(0));
		let attempts_srv = Arc::clone(&attempts);
		let server = MockServer::start(move |_req: MockRequest| {
			let attempts = Arc::clone(&attempts_srv);
			async move {
				let n = attempts.fetch_add(1, Ordering::SeqCst);
				if n < 3 {
					MockResponse::json(503, r#"{"error":"unavailable"}"#)
				} else {
					MockResponse::json(200, r#"{"recovered":true}"#)
				}
			}
		})
		.await;

		let session = Session::new(
			SessionOptions {
				access_token: Some("tok".to_string()),
				credentials: Some(test_credentials()),
				max_http_retries: Some(3),
				request_timeout: Some(Duration::from_secs(2)),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone())
		.with_test_retry_backoff(Duration::from_millis(5));

		let res: serde_json::Value = session
			.request(Method::GET, "/albums/1", None, None, ApiVersion::V1)
			.await
			.expect("should succeed on 3rd retry");
		assert_eq!(res["recovered"], true);
		assert_eq!(attempts.load(Ordering::SeqCst), 4);

		let rl_attempts = Arc::new(AtomicUsize::new(0));
		let rl_attempts_srv = Arc::clone(&rl_attempts);
		let rl_server = MockServer::start(move |_req: MockRequest| {
			let rl_attempts = Arc::clone(&rl_attempts_srv);
			async move {
				if rl_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
					MockResponse::json(429, r#"{"error":"rate_limited"}"#)
						.with_header("Retry-After", "1")
				} else {
					MockResponse::json(200, r#"{"ok":true}"#)
				}
			}
		})
		.await;

		let rl_session = Session::new(
			SessionOptions {
				access_token: Some("tok".to_string()),
				credentials: Some(test_credentials()),
				max_http_retries: Some(1),
				request_timeout: Some(Duration::from_secs(3)),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(rl_server.base_url.clone(), rl_server.base_url.clone())
		.with_test_retry_backoff(Duration::from_millis(5));

		let started = std::time::Instant::now();
		let res: serde_json::Value = rl_session
			.request(Method::GET, "/albums/2", None, None, ApiVersion::V1)
			.await
			.expect("should succeed after Retry-After");
		assert_eq!(res["ok"], true);
		assert!(
			started.elapsed() >= Duration::from_millis(950),
			"expected Retry-After delay >= 950ms, got {:?}",
			started.elapsed()
		);
		assert_eq!(rl_attempts.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn test_header_cache_reuses_and_tracks_direct_option_mutations() {
		let seen = Arc::new(std::sync::Mutex::new(Vec::<MockRequest>::new()));
		let seen_srv = Arc::clone(&seen);
		let server = MockServer::start(move |req: MockRequest| {
			let seen = Arc::clone(&seen_srv);
			async move {
				seen.lock().unwrap().push(req);
				MockResponse::json(200, r#"{"ok":true}"#)
			}
		})
		.await;

		let session = Session::new(
			SessionOptions {
				country_code: Some("US".to_string()),
				access_token: Some("tok_1".to_string()),
				credentials: Some(test_credentials()),
				request_timeout: Some(Duration::from_secs(2)),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone());

		let _: serde_json::Value = session
			.request(
				Method::GET,
				"/tracks/1",
				Some(&[("limit", "10")]),
				None,
				ApiVersion::V1,
			)
			.await
			.expect("first request");
		let _: serde_json::Value = session
			.request(Method::GET, "/tracks/2", None, None, ApiVersion::V1)
			.await
			.expect("second request using cached headers");

		{
			let mut opts = session.options.write().unwrap();
			opts.access_token = Some("tok_2".to_string());
			opts.country_code = Some("DE".to_string());
		}
		let _: serde_json::Value = session
			.request(Method::GET, "/tracks/3", None, None, ApiVersion::V1)
			.await
			.expect("third request after direct mutation");

		{
			let recorded = seen.lock().unwrap();
			assert_eq!(recorded.len(), 3);
			assert_eq!(
				recorded[0].headers.get("authorization").map(String::as_str),
				Some("Bearer tok_1")
			);
			assert_eq!(
				recorded[0].headers.get("x-tidal-token").map(String::as_str),
				Some("test-api-token")
			);
			assert!(recorded[0].path.contains("countryCode=US"));
			assert!(recorded[0].path.contains("deviceType=DESKTOP"));
			assert!(recorded[0].path.contains("limit=10"));
			assert_eq!(
				recorded[1].headers.get("authorization").map(String::as_str),
				Some("Bearer tok_1")
			);
			assert_eq!(
				recorded[2].headers.get("authorization").map(String::as_str),
				Some("Bearer tok_2")
			);
			assert!(recorded[2].path.contains("countryCode=DE"));
		}

		session.clear_tokens();
		let err = session
			.request::<serde_json::Value>(Method::GET, "/tracks/4", None, None, ApiVersion::V1)
			.await
			.expect_err("cleared session must reject requests");
		assert!(matches!(err, TidalError::Authentication(_)));
	}

	#[tokio::test]
	async fn test_device_authorization_direct_deserialization_and_defaults() {
		let server = MockServer::start(move |req: MockRequest| async move {
			assert_eq!(req.path, "/device_authorization");
			assert_eq!(req.method, "POST");
			MockResponse::json(
				200,
				r#"{"deviceCode":"dev-1","userCode":"ABCD-EFGH","verificationUri":"https://link.tidal.com","verificationUriComplete":"https://link.tidal.com/ABCD-EFGH"}"#,
			)
		})
		.await;

		let session = Session::new(
			SessionOptions {
				credentials: Some(test_credentials()),
				request_timeout: Some(Duration::from_secs(2)),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone());

		let resp = session
			.device_authorization()
			.await
			.expect("device authorization");
		assert_eq!(resp.device_code, "dev-1");
		assert_eq!(resp.user_code, "ABCD-EFGH");
		assert_eq!(resp.verification_uri, "https://link.tidal.com");
		assert_eq!(
			resp.verification_uri_complete,
			"https://link.tidal.com/ABCD-EFGH"
		);
		assert_eq!(resp.expires_in, 300);
		assert_eq!(resp.interval, 5);
	}
}
