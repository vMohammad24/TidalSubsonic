use crate::observability::{NoopTidalObserver, TidalObserver};
use crate::tidal::{
	config,
	error::TidalError,
	event_batch::{
		self, CachedDeviceMetadata, ClientsResponse, DEVICE_METADATA_CACHE, DeviceMetadata,
		EVENT_BATCH_URL, MAX_EVENTS_PER_BATCH, PlaybackEvent, TokenClaims,
	},
	models::{AudioMode, Quality, VideoQuality},
};
use crate::util::http_client;
use chrono::Utc;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use tokio::sync::mpsc::Sender;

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

#[derive(Debug, Clone)]
pub struct TokenUpdate {
	pub user_id: i64,
	pub access_token: String,
	pub refresh_token: Option<String>,
	pub token_expiry: Option<u64>,
}

#[derive(Clone)]
pub struct Session {
	client: reqwest::Client,
	pub options: Arc<RwLock<SessionOptions>>,
	pub user_id: Option<i64>,
	pub token_update_tx: Option<Sender<TokenUpdate>>,
	observer: Arc<dyn TidalObserver>,
}

struct RequestObservation {
	observer: Arc<dyn TidalObserver>,
	api_version: &'static str,
	method: &'static str,
	started_at: std::time::Instant,
	finished: bool,
}

impl RequestObservation {
	fn new(
		observer: Arc<dyn TidalObserver>,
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

impl Drop for RequestObservation {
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

impl Session {
	pub fn new(options: SessionOptions, token_update_tx: Option<Sender<TokenUpdate>>) -> Self {
		let client = http_client();

		Self {
			client,
			options: Arc::new(RwLock::new(SessionOptions {
				country_code: options.country_code.or_else(|| Some("US".to_string())),
				quality: options.quality.or(Some(Quality::HiRes)),
				video_quality: options.video_quality.or(Some(VideoQuality::High)),
				audio_mode: options.audio_mode.or(Some(AudioMode::DolbyAtmos)),
				..options
			})),
			user_id: None,
			token_update_tx,
			observer: Arc::new(NoopTidalObserver),
		}
	}

	pub fn with_observer(mut self, observer: Arc<dyn TidalObserver>) -> Self {
		self.observer = observer;
		self
	}

	pub(crate) fn observe_cache_access(
		&self,
		cache: &'static str,
		result: &'static str,
		entries: u64,
	) {
		self.observer.cache_access(cache, result, entries);
	}

	pub async fn device_authorization(&self) -> Result<DeviceAuthorizationResponse, TidalError> {
		let response = self
			.client
			.post(format!("{}/device_authorization", config::AUTH_URL))
			.form(&[
				("client_id", *config::CLIENT_ID),
				("scope", "r_usr w_usr r_sub"),
			])
			.send()
			.await?;

		if !response.status().is_success() {
			let error_text = response.text().await.unwrap_or_default();
			return Err(TidalError::Authentication(error_text));
		}

		let data = response.json::<serde_json::Value>().await?;

		Ok(DeviceAuthorizationResponse {
			device_code: data["deviceCode"].as_str().unwrap_or_default().to_string(),
			user_code: data["userCode"].as_str().unwrap_or_default().to_string(),
			verification_uri: data["verificationUri"]
				.as_str()
				.unwrap_or_default()
				.to_string(),
			verification_uri_complete: data["verificationUriComplete"]
				.as_str()
				.unwrap_or_default()
				.to_string(),
			expires_in: data["expiresIn"].as_u64().unwrap_or(300),
			interval: data["interval"].as_u64().unwrap_or(5),
		})
	}

	async fn send_request_inner(
		&self,
		method: Method,
		url: &str,
		api_version: ApiVersion,
		query: Option<&[(&str, &str)]>,
		form: Option<&[(&str, String)]>,
		json: Option<serde_json::Value>,
	) -> Result<reqwest::Response, TidalError> {
		let mut req = self
			.client
			.request(method.clone(), url)
			.header("X-Tidal-Token", *config::API_TOKEN)
			.header("user-agent", config::CLIENT_USER_AGENT)
			.header("x-tidal-client-version", config::TIDAL_VERSION);

		let (use_oauth, use_session_id, token, session_id, country_code) = {
			let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
			let u_oauth = opts.access_token.is_some();
			let u_session = opts.session_id.is_some() && !u_oauth;
			(
				u_oauth,
				u_session,
				opts.access_token.clone(),
				opts.session_id.clone(),
				opts.country_code.clone(),
			)
		};

		if use_oauth {
			if let Some(tok) = token {
				req = req.header("Authorization", format!("Bearer {}", tok));

				if matches!(
					api_version,
					ApiVersion::V2 | ApiVersion::OpenApi | ApiVersion::Desktop
				) {
					let accept = match api_version {
						ApiVersion::V2 => "application/vnd.tidal.v1+json",
						ApiVersion::OpenApi => "application/vnd.api+json",
						_ => "application/json",
					};
					req = req.header("Accept", accept);
				}
			} else {
				return Err(TidalError::Authentication(
					"OAuth token required but not available.".to_string(),
				));
			}
		} else if use_session_id {
			if let Some(sid) = session_id {
				req = req.header("X-Tidal-SessionId", sid);
			} else {
				return Err(TidalError::Authentication(
					"Session ID required but not available.".to_string(),
				));
			}
		}

		let default_country = "US".to_string();
		let mut final_query = vec![
			(
				"countryCode".to_string(),
				country_code.unwrap_or(default_country),
			),
			("deviceType".to_string(), "DESKTOP".to_string()),
			("locale".to_string(), "en_US".to_string()),
			("platform".to_string(), "DESKTOP".to_string()),
		];

		if let Some(q) = query {
			for (k, v) in q {
				final_query.push((k.to_string(), v.to_string()));
			}
		}

		req = req.query(&final_query);

		if let Some(f) = form {
			req = req.form(f);
		}

		if let Some(j) = json {
			req = req.json(&j);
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
		self.request_full(method, path, query, form, None, api_version)
			.await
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
		let api_version_label = api_version.as_label();
		let method_label = method_label(&method);
		let observation =
			RequestObservation::new(Arc::clone(&self.observer), api_version_label, method_label);
		let result = self
			.request_full_inner(method, path, query, form, json, api_version)
			.await;
		let outcome = match &result {
			Ok(_) => "success",
			Err(TidalError::Authentication(_)) => "authentication_error",
			Err(TidalError::RateLimit) => "rate_limited",
			Err(TidalError::ResourceNotFound(_, _)) => "not_found",
			Err(TidalError::PaymentRequired) => "payment_required",
			Err(TidalError::ApiError(_, _)) => "api_error",
			Err(_) => "transport_error",
		};
		observation.finish(outcome);
		result
	}

	async fn request_full_inner<T: for<'de> Deserialize<'de>>(
		&self,
		method: Method,
		path: &str,
		query: Option<&[(&str, &str)]>,
		form: Option<&[(&str, String)]>,
		json: Option<serde_json::Value>,
		api_version: ApiVersion,
	) -> Result<T, TidalError> {
		let (use_oauth, use_session_id) = {
			let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
			let u_oauth = opts.access_token.is_some();
			let u_session = opts.session_id.is_some() && !u_oauth;
			(u_oauth, u_session)
		};

		if !use_oauth && !use_session_id {
			return Err(TidalError::Authentication(
				"Session is not valid. Please login first.".to_string(),
			));
		}

		let base_url = match api_version {
			ApiVersion::V2 => config::API_V2_URL,
			ApiVersion::OpenApi => config::OPENAPI_V2_URL,
			ApiVersion::Desktop => config::DESKTOP_V1_URL,
			ApiVersion::DesktopV2 => config::DESKTOP_V2_URL,
			ApiVersion::V1 => config::API_URL,
		};

		let url = format!("{}{}", base_url, path);

		let mut retries = 0;
		let max_retries = 2;
		let mut backoff = std::time::Duration::from_millis(200);
		let mut refreshed_token = false;

		loop {
			let request_fut = self.send_request_inner(
				method.clone(),
				&url,
				api_version,
				query,
				form,
				json.clone(),
			);

			match tokio::time::timeout(std::time::Duration::from_secs(15), request_fut).await {
				Ok(Ok(res)) => {
					let status = res.status();

					if status == reqwest::StatusCode::UNAUTHORIZED && use_oauth && !refreshed_token
					{
						refreshed_token = true;
						let _ = self.refresh_access_token().await?;
						continue;
					}

					if (status == reqwest::StatusCode::TOO_MANY_REQUESTS
						|| status.is_server_error())
						&& retries < max_retries
					{
						retries += 1;
						tokio::time::sleep(backoff).await;
						backoff *= 2;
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
						if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
							return Err(TidalError::RateLimit);
						}
						if status == reqwest::StatusCode::PAYMENT_REQUIRED {
							return Err(TidalError::PaymentRequired);
						}

						let text = res.text().await.unwrap_or_default();
						return Err(TidalError::ApiError(status.as_u16(), text));
					}

					let text = res.text().await.unwrap_or_default();
					if text.is_empty() && std::any::type_name::<T>() == "()" {
						return serde_json::from_str("null").map_err(Into::into);
					}

					return serde_json::from_str(&text).map_err(Into::into);
				}
				Ok(Err(e)) => return Err(e),
				Err(_) => {
					if retries < max_retries {
						retries += 1;
						tokio::time::sleep(backoff).await;
						backoff *= 2;
						continue;
					}
					return Err(TidalError::Unexpected("Upstream request timed out".into()));
				}
			}
		}
	}

	pub async fn refresh_access_token(&self) -> Result<TokenResponse, TidalError> {
		let result = self.refresh_access_token_inner().await;
		self.observer
			.auth_refresh_finished(if result.is_ok() { "success" } else { "error" });
		result
	}

	async fn refresh_access_token_inner(&self) -> Result<TokenResponse, TidalError> {
		let (refresh_token, client_id, client_secret) = {
			let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
			let refresh_token = match &opts.refresh_token {
				Some(t) => t.clone(),
				None => {
					return Err(TidalError::Authentication(
						"No refresh token available".to_string(),
					));
				}
			};
			let client_id = *config::CLIENT_ID;
			let client_secret = *config::CLIENT_SECRET;
			(refresh_token, client_id, client_secret)
		};

		let form = vec![
			("client_id", client_id),
			("client_secret", client_secret),
			("refresh_token", refresh_token.as_str()),
			("grant_type", "refresh_token"),
		];

		let response = self
			.client
			.post(format!("{}/token", config::AUTH_URL))
			.form(&form)
			.send()
			.await?;

		let status = response.status();
		let text = response.text().await.unwrap_or_default();

		if !status.is_success() {
			let mut opts = self.options.write().unwrap_or_else(|e| e.into_inner());
			opts.access_token = None;
			opts.refresh_token = None;
			opts.token_expiry = None;
			opts.session_id = None;
			return Err(TidalError::Authentication(format!(
				"Failed to refresh token: {}",
				text
			)));
		}

		let token_resp: TokenResponse = serde_json::from_str(&text)?;
		let now = Utc::now().timestamp() as u64;

		{
			let mut opts = self.options.write().unwrap_or_else(|e| e.into_inner());
			opts.access_token = Some(token_resp.access_token.clone());

			if let Some(ref new_refresh) = token_resp.refresh_token {
				opts.refresh_token = Some(new_refresh.clone());
			}

			opts.token_expiry = Some(now + token_resp.expires_in);
		}

		if let Some(user_id) = self.user_id
			&& let Some(tx) = &self.token_update_tx
		{
			let (access_token, refresh_token, token_expiry) = {
				let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
				(
					opts.access_token.clone().unwrap_or_default(),
					opts.refresh_token.clone(),
					opts.token_expiry,
				)
			};
			let _ = tx
				.send(TokenUpdate {
					user_id,
					access_token,
					refresh_token,
					token_expiry,
				})
				.await;
		}

		Ok(token_resp)
	}

	pub async fn poll_device_authorization(
		&mut self,
		device_code: &str,
	) -> Result<TokenResponse, TidalError> {
		let form = vec![
			("client_id", *config::CLIENT_ID),
			("device_code", device_code),
			("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
			("scope", "r_usr w_usr"),
		];

		let response = self
			.client
			.post(format!("{}/token", config::AUTH_URL))
			.form(&form)
			.send()
			.await?;

		let status = response.status();
		let text = response.text().await.unwrap_or_default();

		if !status.is_success() {
			if text.contains("authorization_pending") {
				return Err(TidalError::Authentication("authorization_pending".into()));
			} else if text.contains("expired_token") {
				return Err(TidalError::Authentication("expired_token".into()));
			} else if text.contains("access_denied") {
				return Err(TidalError::Authentication("access_denied".into()));
			}
			return Err(TidalError::Authentication(text));
		}

		let token_resp: TokenResponse = serde_json::from_str(&text)?;
		let now = Utc::now().timestamp() as u64;

		{
			let mut opts = self.options.write().unwrap_or_else(|e| e.into_inner());
			opts.access_token = Some(token_resp.access_token.clone());
			opts.refresh_token = token_resp.refresh_token.clone();
			opts.token_expiry = Some(now + token_resp.expires_in);
		}

		if let Some(user_val) = &token_resp.user
			&& let Some(id) = user_val.get("userId").and_then(|v| v.as_i64())
		{
			self.user_id = Some(id);
		}

		Ok(token_resp)
	}

	async fn resolve_device_metadata(&self, claims: &TokenClaims) -> DeviceMetadata {
		let Some(user_id) = self
			.user_id
			.or_else(|| claims.uid.and_then(|u| i64::try_from(u).ok()))
		else {
			return DeviceMetadata::default();
		};

		let cache_key = (user_id, claims.cid);
		if let Some(cached) = DEVICE_METADATA_CACHE.get(&cache_key).await {
			return cached.metadata;
		}

		let path = format!("/users/{user_id}/clients");
		let entry = match self
			.request::<ClientsResponse>(Method::GET, &path, None, None, ApiVersion::V1)
			.await
		{
			Ok(resp) => CachedDeviceMetadata {
				metadata: event_batch::device_metadata_from_clients(&resp.into_vec(), claims.cid),
				from_api: true,
			},
			Err(_) => CachedDeviceMetadata {
				metadata: DeviceMetadata::default(),
				from_api: false,
			},
		};

		let metadata = entry.metadata.clone();
		DEVICE_METADATA_CACHE.insert(cache_key, entry).await;
		metadata
	}

	fn current_access_token(&self) -> Result<String, TidalError> {
		let opts = self.options.read().unwrap_or_else(|e| e.into_inner());
		opts.access_token.clone().ok_or_else(|| {
			TidalError::Authentication("OAuth token required for event batch.".to_string())
		})
	}

	pub async fn send_event_batch(&self, events: &[PlaybackEvent]) -> Result<(), TidalError> {
		if events.is_empty() {
			return Ok(());
		}

		let mut last_device = DeviceMetadata::default();
		let mut last_status = 0u16;
		let result: Result<(), TidalError> = async {
			let mut access_token = self.current_access_token()?;
			let mut claims = event_batch::extract_token_claims(&access_token);
			let mut device = self.resolve_device_metadata(&claims).await;
			last_device = device.clone();

			for chunk in events.chunks(MAX_EVENTS_PER_BATCH) {
				let mut refreshed = false;
				loop {
					let form = event_batch::build_batch_form(
						chunk,
						*config::CLIENT_ID,
						&access_token,
						&claims,
						Utc::now().timestamp_millis(),
						&device,
					);

					let response = tokio::time::timeout(
						std::time::Duration::from_secs(15),
						self.client
							.post(EVENT_BATCH_URL)
							.header("Authorization", format!("Bearer {access_token}"))
							.form(&form)
							.send(),
					)
					.await
					.map_err(|_| {
						TidalError::Unexpected("Event batch request timed out".into())
					})??;

					let status = response.status();
					last_status = status.as_u16();
					let body = response.text().await.unwrap_or_default();

					if status == reqwest::StatusCode::UNAUTHORIZED
						|| status == reqwest::StatusCode::FORBIDDEN
					{
						if !refreshed {
							refreshed = true;
							let _ = self.refresh_access_token().await?;
							access_token = self.current_access_token()?;
							claims = event_batch::extract_token_claims(&access_token);
							device = self.resolve_device_metadata(&claims).await;
							last_device = device.clone();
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

		match &result {
			Ok(()) => {
				tracing::debug!(
					count = events.len(),
					status = last_status,
					device_model = %last_device.model,
					device_vendor = %last_device.vendor,
					"Tidal event batch succeeded"
				);
			}
			Err(error) => {
				tracing::warn!(
					count = events.len(),
					status = last_status,
					device_model = %last_device.model,
					device_vendor = %last_device.vendor,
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
