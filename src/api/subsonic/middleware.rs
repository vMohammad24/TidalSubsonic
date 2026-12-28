use crate::api::subsonic::models::SubsonicResponseWrapper;
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::DbManager;
use crate::metrics::Metrics;
use crate::tidal::favorites::{
	FavoritesHandle, FavoritesReadGuard, get_favorites_handle, get_local_favorites_handle,
	has_local_favorites, set_local_favorites_map,
};
use crate::tidal::{api::TidalApi, manager::TidalClientManager};
use crate::util::constant_time_eq;
use crate::util::crypto;
use crate::util::http_client::MergedQueryString;
use crate::util::rate_limit::{RateLimiter, client_peer_key_buf};
use actix_web::body::EitherBody;
use actix_web::{
	HttpMessage, Responder,
	dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready},
	http::{Method, header},
	web,
};
use futures_util::{StreamExt, future::LocalBoxFuture};
use md5;
use moka::sync::Cache;
use std::borrow::Cow;
use std::future::{Ready, ready};
use std::ops::Deref;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::OnceCell;
use tracing::Instrument;

const MAX_FORM_BODY_BYTES: usize = 256 * 1024;
const USER_CACHE_TTL_SECS: u64 = 60;
const USER_CACHE_MAX_CAPACITY: u64 = 10_000;
const AUTH_FAILURE_WINDOW_SECS: u64 = 5 * 60;
const AUTH_FAILURE_IP_LIMIT: u32 = 30;
const AUTH_FAILURE_USER_LIMIT: u32 = 10;
const STACK_USER_KEY_CAP: usize = 192;
const STACK_ENC_PASSWORD_CAP: usize = 256;

struct CachedSubsonicUser {
	tidal_user_id: String,
	enc_password: String,
	use_playlists: bool,
	use_favorites: bool,
	use_event_batch: bool,
}

type UserSlot = Arc<OnceCell<Option<Arc<CachedSubsonicUser>>>>;
static SUBSONIC_USER_CACHE: LazyLock<Cache<String, UserSlot>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(USER_CACHE_MAX_CAPACITY)
		.time_to_live(Duration::from_secs(USER_CACHE_TTL_SECS))
		.build()
});

static AUTH_FAILURE_IP_LIMITER: LazyLock<RateLimiter> =
	LazyLock::new(|| RateLimiter::new(AUTH_FAILURE_IP_LIMIT, AUTH_FAILURE_WINDOW_SECS));

static AUTH_FAILURE_USER_LIMITER: LazyLock<RateLimiter> =
	LazyLock::new(|| RateLimiter::new(AUTH_FAILURE_USER_LIMIT, AUTH_FAILURE_WINDOW_SECS));

static AUTH_IP_LOCKOUT_CACHE: LazyLock<Cache<String, ()>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(USER_CACHE_MAX_CAPACITY)
		.time_to_live(Duration::from_secs(AUTH_FAILURE_WINDOW_SECS))
		.build()
});

static AUTH_USER_LOCKOUT_CACHE: LazyLock<Cache<String, ()>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(USER_CACHE_MAX_CAPACITY)
		.time_to_live(Duration::from_secs(AUTH_FAILURE_WINDOW_SECS))
		.build()
});

pub fn invalidate_subsonic_user_cache(username: &str) {
	SUBSONIC_USER_CACHE.invalidate(username);
	super::now_playing::invalidate(username);
}

pub(crate) fn invalidate_tidal_account(tidal_user_id: &str) {
	for (username, slot) in SUBSONIC_USER_CACHE.iter() {
		if slot
			.get()
			.and_then(Option::as_ref)
			.is_some_and(|details| details.tidal_user_id == tidal_user_id)
		{
			invalidate_subsonic_user_cache(&username);
		}
	}
}

async fn load_subsonic_user<F>(
	username: &str,
	load: impl Fn() -> F,
) -> Result<Option<Arc<CachedSubsonicUser>>, sqlx::Error>
where
	F: Future<Output = Result<Option<(String, String, bool, bool, bool)>, sqlx::Error>>,
{
	let read = || async {
		let Some((tidal_user_id, enc_password, use_playlists, use_favorites, use_event_batch)) =
			load().await?
		else {
			return Ok(None);
		};
		Ok(Some(Arc::new(CachedSubsonicUser {
			tidal_user_id,
			enc_password,
			use_playlists,
			use_favorites,
			use_event_batch,
		})))
	};
	let slot = SUBSONIC_USER_CACHE.get_with_by_ref(username, UserSlot::default);
	let result = slot.get_or_try_init(read).await;
	if let Ok(Some(user)) = result {
		if SUBSONIC_USER_CACHE
			.get(username)
			.is_some_and(|current| Arc::ptr_eq(&slot, &current))
		{
			return Ok(Some(Arc::clone(user)));
		}
		return read().await;
	}
	SUBSONIC_USER_CACHE
		.entry_by_ref(username)
		.and_compute_with(|entry| {
			if entry.is_some_and(|e| Arc::ptr_eq(e.value(), &slot)) {
				moka::ops::compute::Op::Remove
			} else {
				moka::ops::compute::Op::Nop
			}
		});
	result.cloned()
}

#[cfg(test)]
pub(crate) fn insert_test_subsonic_user_cache(username: &str, tidal_user_id: &str) {
	let details = Arc::new(CachedSubsonicUser {
		tidal_user_id: tidal_user_id.to_owned(),
		enc_password: "enc-pw".to_string(),
		use_playlists: true,
		use_favorites: true,
		use_event_batch: false,
	});
	SUBSONIC_USER_CACHE.insert(
		username.to_string(),
		Arc::new(OnceCell::new_with(Some(Some(details)))),
	);
}

#[cfg(test)]
pub(crate) fn is_subsonic_user_cached(username: &str) -> bool {
	SUBSONIC_USER_CACHE.contains_key(username)
}

#[derive(Default)]
struct BorrowedAuthParams<'a> {
	u: Option<Cow<'a, str>>,
	p: Option<Cow<'a, str>>,
	t: Option<Cow<'a, str>>,
	s: Option<Cow<'a, str>>,
	format: &'static str,
}

impl BorrowedAuthParams<'_> {
	fn has_credentials(&self) -> bool {
		self.u.is_some() && (self.p.is_some() || (self.t.is_some() && self.s.is_some()))
	}

	fn is_valid_lengths(&self) -> bool {
		fn check_opt(val: Option<&str>, max: usize) -> bool {
			match val {
				None => true,
				Some(s) => {
					let len = if s.is_ascii() {
						s.len()
					} else {
						s.chars().count()
					};
					(1..=max).contains(&len)
				}
			}
		}
		check_opt(self.u.as_deref(), 128)
			&& check_opt(self.p.as_deref(), 512)
			&& check_opt(self.t.as_deref(), 128)
			&& check_opt(self.s.as_deref(), 128)
	}
}

pub(crate) struct StarredLookup {
	favorites: Option<FavoritesHandle>,
}

impl StarredLookup {
	#[inline]
	pub(crate) fn read(&self) -> StarredGuard<'_> {
		StarredGuard {
			guard: self.favorites.as_ref().and_then(FavoritesHandle::read),
		}
	}
}

pub(crate) struct StarredGuard<'a> {
	guard: Option<FavoritesReadGuard<'a>>,
}

impl StarredGuard<'_> {
	#[cfg(test)]
	#[inline]
	pub(crate) fn empty() -> Self {
		Self { guard: None }
	}

	#[inline]
	pub(crate) fn get(&self, item_id: i64) -> Option<&str> {
		self.guard.as_ref().and_then(|guard| guard.get(item_id))
	}
}

pub struct SubsonicContextInner {
	pub db: Option<web::Data<DbManager>>,
	pub user: String,
	pub format: &'static str,
	pub tidal_api: TidalApi,
	pub use_playlists: bool,
	pub use_favorites: bool,
	pub use_event_batch: bool,
	pub visibility: crate::api::subsonic::visibility::VisibilityPolicy,
}

#[derive(Clone)]
pub struct SubsonicContext(Arc<SubsonicContextInner>, bool);

impl SubsonicContext {
	pub fn new(inner: SubsonicContextInner) -> Self {
		let pending = !inner.use_favorites
			&& inner.tidal_api.user_id().is_some()
			&& !inner.tidal_api.favorites_ready();
		Self(Arc::new(inner), pending)
	}

	pub(super) fn favorites_were_pending(&self) -> bool {
		self.1
	}

	pub(crate) fn starred_lookup(&self) -> StarredLookup {
		let favorites = if self.use_favorites {
			get_local_favorites_handle(&self.user)
		} else {
			self.tidal_api.user_id().and_then(get_favorites_handle)
		};
		StarredLookup { favorites }
	}
}

impl Deref for SubsonicContext {
	type Target = SubsonicContextInner;

	#[inline]
	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

pub struct SubsonicAuth;

fn record_auth_attempt(metrics: Option<&Metrics>, outcome: &'static str) {
	if let Some(metrics) = metrics {
		metrics.record_auth_attempt(outcome);
	}
}

fn subsonic_error_response<B>(
	req: ServiceRequest,
	code: i32,
	message: &'static str,
) -> ServiceResponse<EitherBody<B>> {
	let response =
		SubsonicResponder(SubsonicResponseWrapper::error(code, message)).respond_to(req.request());
	req.into_response(response).map_into_right_body()
}

fn is_form_urlencoded(req: &ServiceRequest) -> bool {
	req.method() == Method::POST
		&& req
			.headers()
			.get(header::CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.and_then(|ct| ct.split(';').next())
			.is_some_and(|mime| {
				mime.trim()
					.eq_ignore_ascii_case("application/x-www-form-urlencoded")
			})
}

fn compact_headers(headers: &mut header::HeaderMap) {
	let keys = headers.len_keys();
	if headers.capacity() > 3 * keys.max(1) {
		let mut compact = header::HeaderMap::with_capacity(keys);
		for (key, value) in std::mem::take(headers) {
			compact.append(key, value);
		}
		*headers = compact;
	}
}

async fn read_form_body(req: &mut ServiceRequest) -> Result<String, &'static str> {
	let content_len = req
		.headers()
		.get(header::CONTENT_LENGTH)
		.and_then(|v| v.to_str().ok())
		.and_then(|s| s.trim().parse::<usize>().ok());
	if content_len.is_some_and(|len| len > MAX_FORM_BODY_BYTES) {
		return Err("Request body too large");
	}
	let mut payload = req.take_payload();
	let mut body = Vec::with_capacity(content_len.unwrap_or(0).min(MAX_FORM_BODY_BYTES));
	while let Some(chunk) = payload.next().await {
		let chunk = chunk.map_err(|_| "Invalid request body")?;
		if body.len().saturating_add(chunk.len()) > MAX_FORM_BODY_BYTES {
			return Err("Request body too large");
		}
		body.extend_from_slice(&chunk);
	}
	String::from_utf8(body).map_err(|_| "Invalid request body")
}

fn decode_form_component(raw: &str) -> Result<Cow<'_, str>, &'static str> {
	if !raw.contains(['+', '%']) {
		return Ok(Cow::Borrowed(raw));
	}
	if !raw.contains('+') {
		return urlencoding::decode(raw).map_err(|_| "Invalid request parameters");
	}
	let replaced = raw.replace('+', " ");
	match urlencoding::decode(&replaced) {
		Ok(Cow::Borrowed(_)) => Ok(Cow::Owned(replaced)),
		Ok(Cow::Owned(decoded)) => Ok(Cow::Owned(decoded)),
		Err(_) => Err("Invalid request parameters"),
	}
}

fn set_auth_param<'a>(
	slot: &mut Option<Cow<'a, str>>,
	raw_val: &'a str,
) -> Result<(), &'static str> {
	let val = decode_form_component(raw_val)?;
	if slot.as_deref().is_some_and(|prev| prev != val.as_ref()) {
		return Err("Invalid request parameters");
	}
	*slot = Some(val);
	Ok(())
}

fn parse_auth_query(query: &str) -> Result<BorrowedAuthParams<'_>, &'static str> {
	let mut parsed = BorrowedAuthParams {
		format: "xml",
		..Default::default()
	};
	for pair in query.split('&') {
		if pair.is_empty() {
			continue;
		}
		let (raw_key, raw_val) = match pair.split_once('=') {
			Some((k, v)) => (k, v),
			None => (pair, ""),
		};
		let key = decode_form_component(raw_key)?;
		match key.as_ref() {
			"u" => set_auth_param(&mut parsed.u, raw_val)?,
			"p" => set_auth_param(&mut parsed.p, raw_val)?,
			"t" => set_auth_param(&mut parsed.t, raw_val)?,
			"s" => set_auth_param(&mut parsed.s, raw_val)?,
			"f" => {
				let fmt = decode_form_component(raw_val)?;
				parsed.format = if fmt.eq_ignore_ascii_case("json") {
					"json"
				} else if fmt.eq_ignore_ascii_case("jsonp") {
					"jsonp"
				} else {
					"xml"
				};
			}
			_ => {}
		}
	}
	Ok(parsed)
}

fn format_user_key_stack<'a>(
	peer_key: &str,
	username: &str,
	buf: &'a mut [u8; STACK_USER_KEY_CAP],
) -> Option<&'a str> {
	let trimmed = username.trim();
	let total_len = peer_key.len() + 1 + trimmed.len();
	if total_len > STACK_USER_KEY_CAP {
		return None;
	}
	buf[..peer_key.len()].copy_from_slice(peer_key.as_bytes());
	buf[peer_key.len()] = b':';
	let user_start = peer_key.len() + 1;
	let user_slice = &mut buf[user_start..total_len];
	user_slice.copy_from_slice(trimmed.as_bytes());
	user_slice.make_ascii_lowercase();
	std::str::from_utf8(&buf[..total_len]).ok()
}

fn format_user_key_heap(peer_key: &str, username: &str) -> String {
	let trimmed = username.trim();
	let mut s = String::with_capacity(peer_key.len() + 1 + trimmed.len());
	s.push_str(peer_key);
	s.push(':');
	let user_start = s.len();
	s.push_str(trimmed);
	s[user_start..].make_ascii_lowercase();
	s
}

#[cfg(test)]
fn verify_credentials(
	plain_password: &str,
	p: Option<&str>,
	t: Option<&str>,
	s: Option<&str>,
) -> bool {
	if plain_password.is_empty() {
		return false;
	}
	if let (Some(token), Some(salt)) = (t, s) {
		let mut provided_digest = [0u8; 16];
		if hex::decode_to_slice(token.as_bytes(), &mut provided_digest).is_err() {
			return false;
		}
		return verify_token_digest(plain_password.as_bytes(), &provided_digest, salt);
	}
	if let Some(p_val) = p {
		return verify_password_with_compare(p_val, |expected| {
			Ok(constant_time_eq(plain_password.as_bytes(), expected))
		})
		.unwrap_or(false);
	}
	false
}

fn verify_token_digest(plain_password: &[u8], provided_digest: &[u8; 16], salt: &str) -> bool {
	if plain_password.is_empty() || std::str::from_utf8(plain_password).is_err() {
		return false;
	}
	let mut ctx = md5::Context::new();
	ctx.consume(plain_password);
	ctx.consume(salt.as_bytes());
	let expected_digest = ctx.finalize();
	constant_time_eq(&expected_digest.0, provided_digest)
}

fn verify_password_with_compare(
	p_val: &str,
	compare: impl FnOnce(&[u8]) -> Result<bool, crypto::CryptoError>,
) -> Result<bool, crypto::CryptoError> {
	if let Some(hex_encoded) = p_val.strip_prefix("enc:") {
		if hex_encoded.is_empty() || !hex_encoded.len().is_multiple_of(2) {
			return Ok(false);
		}
		let decoded_len = hex_encoded.len() / 2;
		if decoded_len <= STACK_ENC_PASSWORD_CAP {
			let mut stack_buf = [0u8; STACK_ENC_PASSWORD_CAP];
			let out = &mut stack_buf[..decoded_len];
			if hex::decode_to_slice(hex_encoded.as_bytes(), out).is_err()
				|| std::str::from_utf8(out).is_err()
			{
				return Ok(false);
			}
			let matched = compare(out);
			out.fill(0);
			return matched;
		}
		let Ok(mut decoded_bytes) = hex::decode(hex_encoded) else {
			return Ok(false);
		};
		if std::str::from_utf8(&decoded_bytes).is_err() {
			decoded_bytes.fill(0);
			return Ok(false);
		}
		let matched = compare(&decoded_bytes);
		decoded_bytes.fill(0);
		return matched;
	}
	if p_val.is_empty() {
		return Ok(false);
	}
	compare(p_val.as_bytes())
}

fn verify_encrypted_credentials(
	enc_password: &str,
	p: Option<&str>,
	t: Option<&str>,
	s: Option<&str>,
) -> Result<bool, crypto::CryptoError> {
	if let (Some(token), Some(salt)) = (t, s) {
		let mut provided_digest = [0u8; 16];
		if hex::decode_to_slice(token.as_bytes(), &mut provided_digest).is_err() {
			return Ok(false);
		}
		return crypto::with_decrypted(enc_password, |plain_password| {
			verify_token_digest(plain_password, &provided_digest, salt)
		});
	}
	if let Some(p_val) = p {
		return verify_password_with_compare(p_val, |expected| {
			crypto::decrypt_and_compare(enc_password, expected)
		});
	}
	Ok(false)
}

impl<S, B> Transform<S, ServiceRequest> for SubsonicAuth
where
	S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = actix_web::Error> + 'static,
	S::Future: 'static,
	B: actix_web::body::MessageBody + 'static,
{
	type Response = ServiceResponse<EitherBody<B>>;
	type Error = actix_web::Error;
	type InitError = ();
	type Transform = SubsonicAuthMiddleware<S>;
	type Future = Ready<Result<Self::Transform, Self::InitError>>;

	fn new_transform(&self, service: S) -> Self::Future {
		ready(Ok(SubsonicAuthMiddleware {
			service: Arc::new(service),
		}))
	}
}

pub struct SubsonicAuthMiddleware<S> {
	service: Arc<S>,
}

enum FastAuthOutcome {
	Public,
	InvalidRequest(&'static str),
	RateLimited {
		username: String,
		peer_key: String,
		span: tracing::Span,
	},
	Authenticated {
		username: String,
		format: &'static str,
		details: Arc<CachedSubsonicUser>,
		span: tracing::Span,
	},
	FailedCached {
		username: String,
		peer_key: String,
		user_key: String,
		span: tracing::Span,
	},
	CacheMiss {
		username: String,
		p: Option<String>,
		t: Option<String>,
		s: Option<String>,
		format: &'static str,
		peer_key: String,
		user_key: String,
		span: tracing::Span,
	},
}

fn evaluate_auth_sync(
	req: &ServiceRequest,
	query_str: &str,
	allow_anonymous: bool,
) -> FastAuthOutcome {
	let metrics = req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref);

	let parsed = match parse_auth_query(query_str) {
		Ok(q) => q,
		Err(msg) => return FastAuthOutcome::InvalidRequest(msg),
	};

	let has_credentials = parsed.has_credentials();
	if allow_anonymous && !has_credentials {
		return FastAuthOutcome::Public;
	}
	if !has_credentials {
		return FastAuthOutcome::InvalidRequest("Required parameter is missing");
	}
	if !parsed.is_valid_lengths() {
		return FastAuthOutcome::InvalidRequest("Invalid request parameters");
	}

	let Some(username_cow) = parsed.u else {
		return FastAuthOutcome::InvalidRequest("Required parameter is missing");
	};
	let username = username_cow.as_ref();
	let format = parsed.format;
	let span = tracing::info_span!(
		"subsonic_request",
		username = %username,
		format = %format,
		path = %req.path()
	);
	let _entered = span.enter();

	let peer_key_buf = client_peer_key_buf(req.request());
	let peer_key = peer_key_buf.as_str();
	let mut user_key_stack = [0u8; STACK_USER_KEY_CAP];
	let user_key: Cow<'_, str> =
		match format_user_key_stack(peer_key, username, &mut user_key_stack) {
			Some(s) => Cow::Borrowed(s),
			None => Cow::Owned(format_user_key_heap(peer_key, username)),
		};

	if AUTH_IP_LOCKOUT_CACHE.contains_key(peer_key)
		|| AUTH_USER_LOCKOUT_CACHE.contains_key(user_key.as_ref())
	{
		drop(_entered);
		return FastAuthOutcome::RateLimited {
			username: username_cow.into_owned(),
			peer_key: peer_key.to_owned(),
			span,
		};
	}

	if let Some(cached) = SUBSONIC_USER_CACHE
		.get(username)
		.and_then(|slot| slot.get().and_then(Option::as_ref).cloned())
	{
		if let Some(metrics) = metrics {
			metrics.record_cache_access(
				"subsonic_user_details",
				"hit",
				SUBSONIC_USER_CACHE.entry_count(),
			);
		}
		let authenticated = match verify_encrypted_credentials(
			&cached.enc_password,
			parsed.p.as_deref(),
			parsed.t.as_deref(),
			parsed.s.as_deref(),
		) {
			Ok(ok) => ok,
			Err(error) => {
				tracing::error!(
					%error,
					%username,
					"Failed to decrypt Subsonic user password"
				);
				false
			}
		};

		if authenticated {
			AUTH_FAILURE_USER_LIMITER.clear(user_key.as_ref());
			drop(_entered);
			FastAuthOutcome::Authenticated {
				username: username_cow.into_owned(),
				format,
				details: cached,
				span,
			}
		} else {
			drop(_entered);
			FastAuthOutcome::FailedCached {
				username: username_cow.into_owned(),
				peer_key: peer_key.to_owned(),
				user_key: user_key.into_owned(),
				span,
			}
		}
	} else {
		if let Some(metrics) = metrics {
			metrics.record_cache_access(
				"subsonic_user_details",
				"miss",
				SUBSONIC_USER_CACHE.entry_count(),
			);
		}
		drop(_entered);
		FastAuthOutcome::CacheMiss {
			username: username_cow.into_owned(),
			p: parsed.p.map(Cow::into_owned),
			t: parsed.t.map(Cow::into_owned),
			s: parsed.s.map(Cow::into_owned),
			format,
			peer_key: peer_key.to_owned(),
			user_key: user_key.into_owned(),
			span,
		}
	}
}

fn handle_auth_failure<B>(
	req: ServiceRequest,
	username: &str,
	peer_key: String,
	user_key: String,
) -> ServiceResponse<EitherBody<B>> {
	let metrics = req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref);
	let ip_allowed = AUTH_FAILURE_IP_LIMITER.check_and_increment(&peer_key);
	let user_allowed = AUTH_FAILURE_USER_LIMITER.check_and_increment(&user_key);
	if !ip_allowed {
		AUTH_IP_LOCKOUT_CACHE.insert(peer_key.clone(), ());
	}
	if !user_allowed {
		AUTH_USER_LOCKOUT_CACHE.insert(user_key, ());
	}
	if !ip_allowed || !user_allowed {
		record_auth_attempt(metrics, "rate_limited");
		tracing::warn!(
			username = %username,
			peer = %peer_key,
			"Subsonic authentication rate limited"
		);
		return subsonic_error_response(req, 40, "Too many failed authentication attempts");
	}
	record_auth_attempt(metrics, "invalid_credentials");
	tracing::warn!(username = %username, "Subsonic authentication failure");
	subsonic_error_response(req, 40, "Wrong username or password")
}

impl<S, B> Service<ServiceRequest> for SubsonicAuthMiddleware<S>
where
	S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = actix_web::Error> + 'static,
	S::Future: 'static,
	B: actix_web::body::MessageBody + 'static,
{
	type Response = ServiceResponse<EitherBody<B>>;
	type Error = actix_web::Error;
	type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

	forward_ready!(service);

	fn call(&self, mut req: ServiceRequest) -> Self::Future {
		let service = Arc::clone(&self.service);
		compact_headers(req.headers_mut());

		Box::pin(async move {
			let path = req.path().strip_suffix(".view").unwrap_or(req.path());
			let discovery = path.ends_with("/getOpenSubsonicExtensions");
			let cover_art = path.ends_with("/getCoverArt");
			let connecting = path.ends_with("/ping") || path.ends_with("/getMusicFolders");
			let defer_preload = path.ends_with("/getAlbumList")
				|| path.ends_with("/getAlbumList2")
				|| path.ends_with("/getGenres");
			let authenticate = |req: &ServiceRequest, query: &str| {
				if discovery {
					FastAuthOutcome::Public
				} else {
					evaluate_auth_sync(req, query, cover_art)
				}
			};

			let outcome = if is_form_urlencoded(&req) {
				let form_body = match read_form_body(&mut req).await {
					Ok(body) => body,
					Err(msg) => {
						record_auth_attempt(
							req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
							"invalid_request",
						);
						tracing::warn!(reason = msg, path = %req.path(), "Invalid Subsonic POST body");
						return Ok(subsonic_error_response(req, 10, msg));
					}
				};
				let query_part = req.query_string();
				let merged = match (query_part.is_empty(), form_body.is_empty()) {
					(true, true) => String::new(),
					(false, true) => query_part.to_string(),
					(true, false) => form_body,
					(false, false) => {
						let mut s = String::with_capacity(query_part.len() + 1 + form_body.len());
						s.push_str(query_part);
						s.push('&');
						s.push_str(&form_body);
						s
					}
				};
				let outcome = authenticate(&req, &merged);
				req.extensions_mut().insert(MergedQueryString(merged));
				outcome
			} else {
				authenticate(&req, req.query_string())
			};

			let (username, format, details, span) = match outcome {
				FastAuthOutcome::Public => {
					record_auth_attempt(
						req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
						"bypassed",
					);
					return service
						.call(req)
						.await
						.map(ServiceResponse::map_into_left_body);
				}
				FastAuthOutcome::InvalidRequest(msg) => {
					record_auth_attempt(
						req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
						"invalid_request",
					);
					return Ok(subsonic_error_response(req, 10, msg));
				}
				FastAuthOutcome::RateLimited {
					username,
					peer_key,
					span,
				} => {
					let _entered = span.enter();
					record_auth_attempt(
						req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
						"rate_limited",
					);
					tracing::warn!(
						username = %username,
						peer = %peer_key,
						"Subsonic authentication rate limited"
					);
					return Ok(subsonic_error_response(
						req,
						40,
						"Too many failed authentication attempts",
					));
				}
				FastAuthOutcome::FailedCached {
					username,
					peer_key,
					user_key,
					span,
				} => {
					let _entered = span.enter();
					return Ok(handle_auth_failure(req, &username, peer_key, user_key));
				}
				FastAuthOutcome::Authenticated {
					username,
					format,
					details,
					span,
				} => (username, format, details, span),
				FastAuthOutcome::CacheMiss {
					username,
					p,
					t,
					s,
					format,
					peer_key,
					user_key,
					span,
				} => {
					let cached = if let Some(db) = req.app_data::<web::Data<DbManager>>() {
						match Box::pin(load_subsonic_user(&username, || {
							db.get_user_details(&username)
						}))
						.instrument(span.clone())
						.await
						{
							Ok(cached) => cached,
							Err(error) => {
								tracing::error!(
									parent: &span,
									%error,
									%username,
									"Failed to load Subsonic user details"
								);
								record_auth_attempt(
									req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
									"db_error",
								);
								return Ok(subsonic_error_response(
									req,
									0,
									"Internal server error",
								));
							}
						}
					} else {
						None
					};

					let Some(details) = cached.filter(|user| {
						let _entered = span.enter();
						match verify_encrypted_credentials(
							&user.enc_password,
							p.as_deref(),
							t.as_deref(),
							s.as_deref(),
						) {
							Ok(ok) => ok,
							Err(error) => {
								tracing::error!(
									%error,
									%username,
									"Failed to decrypt Subsonic user password"
								);
								false
							}
						}
					}) else {
						let _entered = span.enter();
						return Ok(handle_auth_failure(req, &username, peer_key, user_key));
					};
					AUTH_FAILURE_USER_LIMITER.clear(user_key.as_str());
					(username, format, details, span)
				}
			};

			async move {
				if details.use_favorites
					&& !has_local_favorites(&username)
					&& let Some(db) = req.app_data::<web::Data<DbManager>>().cloned()
					&& let Ok(favs) = Box::pin(db.get_all_local_favorites_map(&username)).await
				{
					set_local_favorites_map(&username, favs);
				}

				let visibility = if let Some(cached) =
					crate::api::subsonic::visibility::get_cached_visibility_policy(&username)
				{
					cached
				} else if let Some(db) = req.app_data::<web::Data<DbManager>>().cloned() {
					let blocked = match Box::pin(db.list_blocked_entities(&username)).await {
						Ok(blocked) => blocked,
						Err(error) => {
							tracing::error!(
								%error,
								%username,
								"failed to load content visibility policy"
							);
							return Ok(subsonic_error_response(
								req,
								0,
								"Unable to load content visibility policy",
							));
						}
					};
					let mut visibility =
						crate::api::subsonic::visibility::VisibilityPolicy::default();
					for entity in blocked {
						if visibility
							.insert(entity.entity_kind, &entity.entity_id)
							.is_err()
						{
							tracing::warn!(
								entity_id = %entity.entity_id,
								%username,
								"ignoring invalid blocked Tidal entity ID"
							);
						}
					}
					crate::api::subsonic::visibility::set_cached_visibility_policy(
						&username,
						visibility.clone(),
					);
					visibility
				} else {
					return Ok(subsonic_error_response(
						req,
						0,
						"Database manager not available",
					));
				};

				let tidal_api = if let Some(manager) =
					req.app_data::<web::Data<TidalClientManager>>().cloned()
				{
					match manager
						.get_client_for_tidal_user(&details.tidal_user_id)
						.await
					{
						Ok(session) => {
							let api = super::enrichment::tidal_api(session);
							if !defer_preload {
								api.preload_if_needed();
							}
							if connecting && !details.use_playlists {
								api.preload_user_mixes(Arc::clone(&manager.db));
							}
							api
						}
						Err(error) => {
							tracing::warn!(
								%error,
								%username,
								"Tidal client unavailable for Subsonic user"
							);
							record_auth_attempt(
								req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
								"tidal_unavailable",
							);
							return Ok(subsonic_error_response(
								req,
								0,
								"Tidal account unavailable",
							));
						}
					}
				} else {
					record_auth_attempt(
						req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
						"tidal_unavailable",
					);
					return Ok(subsonic_error_response(
						req,
						0,
						"Tidal client manager not available",
					));
				};

				record_auth_attempt(
					req.app_data::<web::Data<Metrics>>().map(web::Data::get_ref),
					"success",
				);
				let ctx = SubsonicContext::new(SubsonicContextInner {
					db: req.app_data::<web::Data<DbManager>>().cloned(),
					user: username,
					format,
					tidal_api,
					use_playlists: details.use_playlists,
					use_favorites: details.use_favorites,
					use_event_batch: details.use_event_batch,
					visibility,
				});
				req.extensions_mut().insert(ctx.clone());
				super::reads::serve(service.as_ref(), req, &ctx).await
			}
			.instrument(span)
			.await
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::util::http_client::QsQuery;
	use actix_web::{App, HttpResponse, test, web};
	use serde::Deserialize;
	use std::net::{IpAddr, Ipv4Addr, SocketAddr};

	#[actix_web::test]
	async fn compact_headers_keeps_repeated_values_in_order() {
		let mut headers = header::HeaderMap::with_capacity(16);
		headers.append(
			header::ACCEPT,
			header::HeaderValue::from_static("application/json"),
		);
		headers.append(
			header::ACCEPT,
			header::HeaderValue::from_static("application/xml"),
		);
		let capacity = headers.capacity();
		compact_headers(&mut headers);
		assert!(headers.capacity() < capacity);
		let mut values = headers.get_all(header::ACCEPT);
		assert_eq!(
			values.next().and_then(|v| v.to_str().ok()),
			Some("application/json")
		);
		assert_eq!(
			values.next().and_then(|v| v.to_str().ok()),
			Some("application/xml")
		);
		assert!(values.next().is_none());
	}

	async fn dummy_handler() -> HttpResponse {
		HttpResponse::Ok().body("OK")
	}

	#[derive(Deserialize)]
	struct CoverArtEchoQuery {
		id: String,
		size: Option<u32>,
	}

	async fn cover_art_echo_handler(query: QsQuery<CoverArtEchoQuery>) -> HttpResponse {
		HttpResponse::Ok().body(format!("id={};size={:?}", query.id, query.size))
	}

	#[actix_web::test]
	async fn test_unauthenticated_request_missing_credentials() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/getMusicFolders", web::get().to(dummy_handler)),
		)
		.await;

		let req = test::TestRequest::get()
			.uri("/rest/getMusicFolders")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
				8080,
			))
			.to_request();
		let res = test::call_service(&app, req).await;
		assert_eq!(res.status(), actix_web::http::StatusCode::OK);

		let body = test::read_body(res).await;
		let body_str = String::from_utf8_lossy(&body);
		assert!(body_str.contains("status=\"failed\""));
		assert!(body_str.contains("code=\"10\""));
	}

	#[actix_web::test]
	async fn test_malformed_credentials_does_not_leak_errors() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/getMusicFolders", web::get().to(dummy_handler)),
		)
		.await;

		let req = test::TestRequest::get()
			.uri("/rest/getMusicFolders?u=invalid_user&p=invalid_pass&v=1.16.1&c=test")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)),
				8080,
			))
			.to_request();
		let res = test::call_service(&app, req).await;
		assert_eq!(res.status(), actix_web::http::StatusCode::OK);

		let body = test::read_body(res).await;
		let body_str = String::from_utf8_lossy(&body);
		assert!(body_str.contains("status=\"failed\""));
		assert!(body_str.contains("code=\"40\""));
		assert!(body_str.contains("Wrong username or password"));
		assert!(!body_str.contains("postgres"));
		assert!(!body_str.contains("SELECT"));
		assert!(!body_str.contains("sqlx"));
	}

	#[actix_web::test]
	async fn test_ping_requires_authentication_and_returns_error_40() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/ping", web::get().to(dummy_handler))
				.route("/rest/ping.view", web::get().to(dummy_handler)),
		)
		.await;

		let req_xml = test::TestRequest::get()
			.uri("/rest/ping.view?u=guest&p=wrong&v=1.16.1&c=test")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 3)),
				8080,
			))
			.to_request();
		let res_xml = test::call_service(&app, req_xml).await;
		assert_eq!(res_xml.status(), actix_web::http::StatusCode::OK);
		let xml_body = String::from_utf8_lossy(&test::read_body(res_xml).await).into_owned();
		assert!(xml_body.contains("status=\"failed\""));
		assert!(xml_body.contains("code=\"40\""));
		assert!(xml_body.contains("Wrong username or password"));

		let req_json = test::TestRequest::get()
			.uri("/rest/ping?u=guest&p=wrong&f=json&v=1.16.1&c=test")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 3)),
				8080,
			))
			.to_request();
		let res_json = test::call_service(&app, req_json).await;
		assert_eq!(res_json.status(), actix_web::http::StatusCode::OK);
		let json_val: serde_json::Value = test::read_body_json(res_json).await;
		assert_eq!(json_val["subsonic-response"]["status"], "failed");
		assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);
		assert_eq!(
			json_val["subsonic-response"]["error"]["message"],
			"Wrong username or password"
		);
	}

	#[actix_web::test]
	async fn test_cover_art_passthrough_without_creds_and_auth_with_creds() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/getCoverArt.view", web::get().to(dummy_handler)),
		)
		.await;

		let req_public = test::TestRequest::get()
			.uri("/rest/getCoverArt.view?id=550e8400-e29b-41d4-a716-446655440000")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 4)),
				8080,
			))
			.to_request();
		let res_public = test::call_service(&app, req_public).await;
		assert_eq!(res_public.status(), actix_web::http::StatusCode::OK);
		assert_eq!(test::read_body(res_public).await, "OK");

		let req_bad_creds = test::TestRequest::get()
			.uri("/rest/getCoverArt.view?u=guest&p=wrong&id=12345&f=json")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 4)),
				8080,
			))
			.to_request();
		let res_bad_creds = test::call_service(&app, req_bad_creds).await;
		assert_eq!(res_bad_creds.status(), actix_web::http::StatusCode::OK);
		let json_val: serde_json::Value = test::read_body_json(res_bad_creds).await;
		assert_eq!(json_val["subsonic-response"]["status"], "failed");
		assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);
	}

	#[actix_web::test]
	async fn test_post_form_post_body_auth_and_merged_query() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/ping", web::post().to(dummy_handler))
				.route("/rest/getCoverArt", web::post().to(cover_art_echo_handler)),
		)
		.await;

		let req_auth = test::TestRequest::post()
			.uri("/rest/ping")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 5)),
				8080,
			))
			.insert_header((
				header::CONTENT_TYPE,
				"application/x-www-form-urlencoded; charset=utf-8",
			))
			.set_payload("u=alice&p=enc%3A736563726574&f=json&v=1.16.1&c=test")
			.to_request();
		let res_auth = test::call_service(&app, req_auth).await;
		assert_eq!(res_auth.status(), actix_web::http::StatusCode::OK);
		let json_val: serde_json::Value = test::read_body_json(res_auth).await;
		assert_eq!(json_val["subsonic-response"]["status"], "failed");
		assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);

		let req_merged = test::TestRequest::post()
			.uri("/rest/getCoverArt?size=300")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 5)),
				8080,
			))
			.insert_header((header::CONTENT_TYPE, "application/x-www-form-urlencoded"))
			.set_payload("id=550e8400-e29b-41d4-a716-446655440000")
			.to_request();
		let res_merged = test::call_service(&app, req_merged).await;
		assert_eq!(res_merged.status(), actix_web::http::StatusCode::OK);
		assert_eq!(
			test::read_body(res_merged).await,
			"id=550e8400-e29b-41d4-a716-446655440000;size=Some(300)"
		);

		let oversized = "a=".to_string() + &"x".repeat(MAX_FORM_BODY_BYTES + 1);
		let req_big = test::TestRequest::post()
			.uri("/rest/ping?f=json")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 5)),
				8080,
			))
			.insert_header((header::CONTENT_TYPE, "application/x-www-form-urlencoded"))
			.set_payload(oversized)
			.to_request();
		let res_big = test::call_service(&app, req_big).await;
		assert_eq!(res_big.status(), actix_web::http::StatusCode::OK);
		let big_json: serde_json::Value = test::read_body_json(res_big).await;
		assert_eq!(big_json["subsonic-response"]["error"]["code"], 10);
	}

	#[actix_web::test]
	async fn test_subsonic_auth_rejects_invalid_token() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/getArtists", web::get().to(dummy_handler)),
		)
		.await;

		let req = test::TestRequest::get()
			.uri("/rest/getArtists?u=user1&t=invalid_token_12345&s=salt123&v=1.16.1&c=test")
			.peer_addr(SocketAddr::new(
				IpAddr::V4(Ipv4Addr::new(198, 51, 100, 6)),
				8080,
			))
			.to_request();

		let res = test::call_service(&app, req).await;
		assert_eq!(res.status(), actix_web::http::StatusCode::OK);
		let body = String::from_utf8_lossy(&test::read_body(res).await).into_owned();
		assert!(body.contains("status=\"failed\""));
		assert!(body.contains("code=\"40\""));
	}

	#[actix_web::test]
	async fn test_failed_auth_rate_limiting_locks_out_user() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/ping", web::get().to(dummy_handler)),
		)
		.await;
		let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 99)), 9999);

		for _ in 0..AUTH_FAILURE_USER_LIMIT {
			let req = test::TestRequest::get()
				.uri("/rest/ping?u=ratelimit_target&p=wrong&f=json")
				.peer_addr(peer)
				.to_request();
			let res = test::call_service(&app, req).await;
			let json_val: serde_json::Value = test::read_body_json(res).await;
			assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);
			assert_eq!(
				json_val["subsonic-response"]["error"]["message"],
				"Wrong username or password"
			);
		}

		let req = test::TestRequest::get()
			.uri("/rest/ping?u=ratelimit_target&p=wrong&f=json")
			.peer_addr(peer)
			.to_request();
		let res = test::call_service(&app, req).await;
		let json_val: serde_json::Value = test::read_body_json(res).await;
		assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);
		assert_eq!(
			json_val["subsonic-response"]["error"]["message"],
			"Too many failed authentication attempts"
		);
	}

	#[actix_web::test]
	async fn test_failed_auth_rate_limiting_locks_out_ip_across_users() {
		let app = test::init_service(
			App::new()
				.wrap(SubsonicAuth)
				.route("/rest/ping", web::get().to(dummy_handler)),
		)
		.await;
		let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 100)), 9999);

		for i in 0..AUTH_FAILURE_IP_LIMIT {
			let req = test::TestRequest::get()
				.uri(&format!("/rest/ping?u=spray_user_{i}&p=wrong&f=json"))
				.peer_addr(peer)
				.to_request();
			let res = test::call_service(&app, req).await;
			let json_val: serde_json::Value = test::read_body_json(res).await;
			assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);
			assert_eq!(
				json_val["subsonic-response"]["error"]["message"],
				"Wrong username or password"
			);
		}

		let req = test::TestRequest::get()
			.uri("/rest/ping?u=spray_user_fresh&p=wrong&f=json")
			.peer_addr(peer)
			.to_request();
		let res = test::call_service(&app, req).await;
		let json_val: serde_json::Value = test::read_body_json(res).await;
		assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);
		assert_eq!(
			json_val["subsonic-response"]["error"]["message"],
			"Too many failed authentication attempts"
		);
	}

	#[::core::prelude::v1::test]
	fn test_verify_credentials_plaintext_token_and_hex_encoded() {
		let password = "my_subsonic_password_café!";
		let salt = "c1b2a3";
		let expected_token = format!("{:x}", md5::compute(format!("{password}{salt}")));
		let expected_token_upper = expected_token.to_ascii_uppercase();
		let hex_encoded = format!("enc:{}", hex::encode(password.as_bytes()));
		let hex_encoded_upper = format!("enc:{}", hex::encode_upper(password.as_bytes()));

		assert!(verify_credentials(password, Some(password), None, None));
		assert!(!verify_credentials(password, Some("wrong"), None, None));

		assert!(verify_credentials(
			password,
			None,
			Some(&expected_token),
			Some(salt)
		));
		assert!(verify_credentials(
			password,
			None,
			Some(&expected_token_upper),
			Some(salt)
		));
		assert!(!verify_credentials(
			password,
			None,
			Some(&expected_token),
			Some("wrong_salt")
		));

		assert!(verify_credentials(password, Some(&hex_encoded), None, None));
		assert!(verify_credentials(
			password,
			Some(&hex_encoded_upper),
			None,
			None
		));
		assert!(!verify_credentials(
			password,
			Some("enc:77726f6e67"),
			None,
			None
		));
		assert!(!verify_credentials(password, Some("enc:zzzz"), None, None));
		assert!(!verify_credentials(password, Some("enc:123"), None, None));
		assert!(!verify_credentials(password, Some("enc:ffff"), None, None));
		assert!(!verify_credentials(password, Some("enc:"), None, None));

		let long_pw = "a".repeat(300);
		let long_enc = format!("enc:{}", hex::encode(long_pw.as_bytes()));
		assert!(verify_credentials(&long_pw, Some(&long_enc), None, None));

		assert!(!verify_credentials("", Some(""), None, None));
		assert!(!verify_credentials("", Some("enc:"), None, None));
	}

	#[::core::prelude::v1::test]
	fn test_user_key_stack_and_heap_paths() {
		let mut stack_buf = [0u8; STACK_USER_KEY_CAP];
		assert_eq!(
			format_user_key_stack("127.0.0.1", "  Alice  ", &mut stack_buf),
			Some("127.0.0.1:alice")
		);

		let long_user = "U".repeat(300);
		assert!(format_user_key_stack("2001:db8::1", &long_user, &mut stack_buf).is_none());
		assert_eq!(
			format_user_key_heap("2001:db8::1", &long_user),
			format!("2001:db8::1:{}", "u".repeat(300))
		);
	}

	#[tokio::test]
	async fn invalidation_discards_a_pending_account_lookup() {
		let user = "cache-race-test-user";
		let first = std::cell::Cell::new(true);
		let cached = load_subsonic_user(user, || async {
			if first.replace(false) {
				invalidate_subsonic_user_cache(user);
				return Ok(Some(("old".into(), "old-pw".into(), true, true, false)));
			}
			Ok(None)
		})
		.await
		.expect("user lookup");
		assert!(cached.is_none());
		assert!(!is_subsonic_user_cached(user));
	}

	#[tokio::test]
	async fn evicted_account_lookup_still_authenticates_from_a_fresh_row() {
		let user = "cache-eviction-test-user";
		let first = std::cell::Cell::new(true);
		let details = load_subsonic_user(user, || async {
			let account = if first.replace(false) {
				SUBSONIC_USER_CACHE.invalidate(user);
				"old"
			} else {
				"new"
			};
			Ok(Some((account.into(), "pw".into(), true, true, false)))
		})
		.await
		.expect("lookup")
		.expect("fresh user");
		assert_eq!(details.tidal_user_id, "new");
		assert!(!is_subsonic_user_cached(user));
	}

	#[tokio::test]
	async fn concurrent_auth_loads_share_the_account_row() {
		let user = "cache-overlap-test-user";
		let calls = std::cell::Cell::new(0);
		let load = || async {
			calls.set(calls.get() + 1);
			tokio::task::yield_now().await;
			Ok(Some(("account".into(), "pw".into(), false, true, false)))
		};
		let (first, second) = tokio::join!(
			load_subsonic_user(user, load),
			load_subsonic_user(user, load)
		);
		let first = first.expect("first load").expect("first user");
		let second = second.expect("second load").expect("second user");
		assert!(Arc::ptr_eq(&first, &second));
		assert_eq!(calls.get(), 1);
		assert_eq!(first.tidal_user_id, "account");
		invalidate_subsonic_user_cache(user);
	}

	#[tokio::test]
	async fn missing_and_failed_auth_lookups_leave_no_cached_user() {
		let user = "cache-failure-test-user";
		let missing = load_subsonic_user(user, || async { Ok(None) }).await;
		assert!(matches!(missing, Ok(None)));
		assert!(!is_subsonic_user_cached(user));
		let failed = load_subsonic_user(user, || async { Err(sqlx::Error::PoolClosed) }).await;
		assert!(failed.is_err());
		assert!(!is_subsonic_user_cached(user));
	}

	#[::core::prelude::v1::test]
	fn test_subsonic_user_cache_invalidation() {
		let user = "cache-invalidation-test-user";
		invalidate_subsonic_user_cache(user);
		assert!(!is_subsonic_user_cached(user));

		insert_test_subsonic_user_cache(user, "tidal-1");
		assert!(is_subsonic_user_cached(user));

		invalidate_subsonic_user_cache(user);
		assert!(!is_subsonic_user_cached(user));
	}

	#[::core::prelude::v1::test]
	fn test_parse_auth_query_borrowing_decoding_and_hpp() {
		let borrowed = parse_auth_query("u=alice&t=deadbeef&s=salt&f=JSON&v=1.16.1&c=app")
			.expect("parse simple query");
		assert!(matches!(borrowed.u, Some(Cow::Borrowed("alice"))));
		assert!(matches!(borrowed.t, Some(Cow::Borrowed("deadbeef"))));
		assert!(matches!(borrowed.s, Some(Cow::Borrowed("salt"))));
		assert_eq!(borrowed.format, "json");
		assert!(borrowed.has_credentials());
		assert!(borrowed.is_valid_lengths());

		let decoded =
			parse_auth_query("u=alice+smith&p=pass%20word&f=jsonp").expect("parse encoded query");
		assert_eq!(decoded.u.as_deref(), Some("alice smith"));
		assert_eq!(decoded.p.as_deref(), Some("pass word"));
		assert_eq!(decoded.format, "jsonp");

		assert!(parse_auth_query("u=alice&u=alice&p=secret").is_ok());
		assert!(parse_auth_query("u=alice&u=bob&p=secret").is_err());

		assert!(parse_auth_query("u=alice%FF&p=secret").is_err());

		let ok_unicode = format!("u={}&p=x", "é".repeat(128));
		assert!(parse_auth_query(&ok_unicode).unwrap().is_valid_lengths());
		let bad_unicode = format!("u={}&p=x", "é".repeat(129));
		assert!(!parse_auth_query(&bad_unicode).unwrap().is_valid_lengths());
	}
}
