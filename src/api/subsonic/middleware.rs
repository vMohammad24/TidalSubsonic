use crate::api::subsonic::models::SubsonicResponseWrapper;
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::DbManager;
use crate::metrics::Metrics;
use crate::tidal::{api::TidalApi, manager::TidalClientManager};
use crate::util::constant_time_eq;
use crate::util::crypto;
use crate::util::http_client::MergedQueryString;
use crate::util::rate_limit::{RateLimiter, client_peer_key};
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
use serde::Deserialize;
use std::future::{Ready, ready};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tracing::Instrument;
use validator::Validate;

const MAX_FORM_BODY_BYTES: usize = 256 * 1024;
const USER_CACHE_TTL_SECS: u64 = 60;
const USER_CACHE_MAX_CAPACITY: u64 = 10_000;
const AUTH_FAILURE_WINDOW_SECS: u64 = 5 * 60;
const AUTH_FAILURE_IP_LIMIT: u32 = 30;
const AUTH_FAILURE_USER_LIMIT: u32 = 10;

type SubsonicUserDetails = (String, String, bool, bool, bool);

static SUBSONIC_USER_CACHE: LazyLock<Cache<String, SubsonicUserDetails>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(USER_CACHE_MAX_CAPACITY)
		.time_to_live(Duration::from_secs(USER_CACHE_TTL_SECS))
		.build()
});

static AUTH_FAILURE_IP_LIMITER: LazyLock<RateLimiter> =
	LazyLock::new(|| RateLimiter::new(AUTH_FAILURE_IP_LIMIT, AUTH_FAILURE_WINDOW_SECS));

static AUTH_FAILURE_USER_LIMITER: LazyLock<RateLimiter> =
	LazyLock::new(|| RateLimiter::new(AUTH_FAILURE_USER_LIMIT, AUTH_FAILURE_WINDOW_SECS));

static AUTH_LOCKOUT_CACHE: LazyLock<Cache<String, ()>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(USER_CACHE_MAX_CAPACITY)
		.time_to_live(Duration::from_secs(AUTH_FAILURE_WINDOW_SECS))
		.build()
});

pub fn invalidate_subsonic_user_cache(username: &str) {
	SUBSONIC_USER_CACHE.invalidate(username);
}

#[cfg(test)]
pub(crate) fn insert_test_subsonic_user_cache(username: &str, tidal_user_id: &str) {
	SUBSONIC_USER_CACHE.insert(
		username.to_string(),
		(
			tidal_user_id.to_string(),
			"enc-pw".to_string(),
			true,
			true,
			false,
		),
	);
}

#[cfg(test)]
pub(crate) fn is_subsonic_user_cached(username: &str) -> bool {
	SUBSONIC_USER_CACHE.get(username).is_some()
}

#[derive(Clone, Default, Deserialize, Debug, Validate)]
pub struct SubsonicQuery {
	#[validate(length(min = 1, max = 128))]
	pub u: Option<String>,
	#[validate(length(min = 1, max = 512))]
	pub p: Option<String>,
	#[validate(length(min = 1, max = 128))]
	pub t: Option<String>,
	#[validate(length(min = 1, max = 128))]
	pub s: Option<String>,
	pub f: Option<String>,
}

#[derive(Clone)]
pub struct SubsonicContext {
	pub user: String,
	pub format: String,
	pub tidal_api: TidalApi,
	pub use_playlists: bool,
	pub use_favorites: bool,
	pub use_event_batch: bool,
	pub visibility: crate::api::subsonic::visibility::VisibilityPolicy,
}

impl SubsonicContext {
	pub fn get_starred_date(&self, item_id: i64) -> Option<String> {
		if self.use_favorites {
			crate::tidal::favorites::get_local_favorite_date(&self.user, item_id)
		} else {
			self.tidal_api
				.user_id()
				.and_then(|uid| crate::tidal::favorites::get_favorite_date(uid, item_id))
		}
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
	message: &str,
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

async fn read_form_body(req: &mut ServiceRequest) -> Result<String, &'static str> {
	let mut payload = req.take_payload();
	let mut body = Vec::new();
	while let Some(chunk) = payload.next().await {
		let chunk = chunk.map_err(|_| "Invalid request body")?;
		if body.len().saturating_add(chunk.len()) > MAX_FORM_BODY_BYTES {
			return Err("Request body too large");
		}
		body.extend_from_slice(&chunk);
	}
	String::from_utf8(body).map_err(|_| "Invalid request body")
}

fn decode_form_component(raw: &str) -> Result<String, &'static str> {
	let replaced = raw.replace('+', " ");
	urlencoding::decode(&replaced)
		.map(std::borrow::Cow::into_owned)
		.map_err(|_| "Invalid request parameters")
}

fn set_auth_param(slot: &mut Option<String>, raw_val: &str) -> Result<(), &'static str> {
	let val = decode_form_component(raw_val)?;
	if slot.as_deref().is_some_and(|prev| prev != val) {
		return Err("Invalid request parameters");
	}
	*slot = Some(val);
	Ok(())
}

fn parse_auth_query(query: &str) -> Result<SubsonicQuery, &'static str> {
	let mut parsed = SubsonicQuery::default();
	for pair in query.split('&') {
		if pair.is_empty() {
			continue;
		}
		let (raw_key, raw_val) = match pair.split_once('=') {
			Some((k, v)) => (k, v),
			None => (pair, ""),
		};
		let key = decode_form_component(raw_key)?;
		match key.as_str() {
			"u" => set_auth_param(&mut parsed.u, raw_val)?,
			"p" => set_auth_param(&mut parsed.p, raw_val)?,
			"t" => set_auth_param(&mut parsed.t, raw_val)?,
			"s" => set_auth_param(&mut parsed.s, raw_val)?,
			"f" => {
				parsed.f = Some(decode_form_component(raw_val)?);
			}
			_ => {}
		}
	}
	Ok(parsed)
}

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
		let token_expected = format!("{:x}", md5::compute(format!("{plain_password}{salt}")));
		let token_lower = token.to_ascii_lowercase();
		return constant_time_eq(token_expected.as_bytes(), token_lower.as_bytes());
	}
	if let Some(p_val) = p {
		if let Some(hex_encoded) = p_val.strip_prefix("enc:") {
			let Ok(decoded_bytes) = hex::decode(hex_encoded) else {
				return false;
			};
			let Ok(decoded_password) = String::from_utf8(decoded_bytes) else {
				return false;
			};
			return constant_time_eq(plain_password.as_bytes(), decoded_password.as_bytes());
		}
		return constant_time_eq(plain_password.as_bytes(), p_val.as_bytes());
	}
	false
}

impl<S, B> Transform<S, ServiceRequest> for SubsonicAuth
where
	S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = actix_web::Error> + 'static,
	S::Future: 'static,
	B: 'static,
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

impl<S, B> Service<ServiceRequest> for SubsonicAuthMiddleware<S>
where
	S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = actix_web::Error> + 'static,
	S::Future: 'static,
	B: 'static,
{
	type Response = ServiceResponse<EitherBody<B>>;
	type Error = actix_web::Error;
	type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

	forward_ready!(service);

	fn call(&self, mut req: ServiceRequest) -> Self::Future {
		let service = self.service.clone();
		let metrics = req
			.app_data::<web::Data<Metrics>>()
			.map(|metrics| metrics.get_ref().clone());
		let db = req
			.app_data::<web::Data<DbManager>>()
			.map(|d| d.get_ref().clone());
		let manager = req
			.app_data::<web::Data<TidalClientManager>>()
			.map(|d| d.get_ref().clone());
		let path = req.path().to_string();
		let is_cover_art = path.ends_with("/getCoverArt.view") || path.ends_with("/getCoverArt");

		Box::pin(async move {
			let merged_query = if is_form_urlencoded(&req) {
				let form_body = match read_form_body(&mut req).await {
					Ok(body) => body,
					Err(msg) => {
						record_auth_attempt(metrics.as_ref(), "invalid_request");
						tracing::warn!(reason = msg, path = %path, "Invalid Subsonic POST body");
						return Ok(subsonic_error_response(req, 10, msg));
					}
				};
				let query_part = req.query_string();
				let merged = match (query_part.is_empty(), form_body.is_empty()) {
					(true, true) => String::new(),
					(false, true) => query_part.to_string(),
					(true, false) => form_body,
					(false, false) => format!("{query_part}&{form_body}"),
				};
				req.extensions_mut()
					.insert(MergedQueryString(merged.clone()));
				merged
			} else {
				req.query_string().to_string()
			};

			let query = match parse_auth_query(&merged_query) {
				Ok(q) => q,
				Err(msg) => {
					record_auth_attempt(metrics.as_ref(), "invalid_request");
					return Ok(subsonic_error_response(req, 10, msg));
				}
			};

			let has_credentials = query.u.is_some()
				&& (query.p.is_some() || (query.t.is_some() && query.s.is_some()));

			if is_cover_art && !has_credentials {
				record_auth_attempt(metrics.as_ref(), "bypassed");
				return service
					.call(req)
					.await
					.map(ServiceResponse::map_into_left_body);
			}

			if !has_credentials {
				record_auth_attempt(metrics.as_ref(), "invalid_request");
				return Ok(subsonic_error_response(
					req,
					10,
					"Required parameter is missing",
				));
			}

			if query.validate().is_err() {
				record_auth_attempt(metrics.as_ref(), "invalid_request");
				return Ok(subsonic_error_response(
					req,
					10,
					"Invalid request parameters",
				));
			}

			let SubsonicQuery { u, p, t, s, f } = query;
			let Some(username) = u else {
				record_auth_attempt(metrics.as_ref(), "invalid_request");
				return Ok(subsonic_error_response(
					req,
					10,
					"Required parameter is missing",
				));
			};
			let format = match f.as_deref() {
				Some(fmt) if fmt.eq_ignore_ascii_case("json") => "json".to_string(),
				Some(fmt) if fmt.eq_ignore_ascii_case("jsonp") => "jsonp".to_string(),
				_ => "xml".to_string(),
			};

			let span = tracing::info_span!(
				"subsonic_request",
				username = %username,
				format = %format,
				path = %path
			);

			async move {
				let peer_key = client_peer_key(req.request());
				let user_key = format!("{peer_key}:{}", username.trim().to_ascii_lowercase());
				let ip_lockout_key = format!("ip:{peer_key}");
				let user_lockout_key = format!("user:{user_key}");
				if AUTH_LOCKOUT_CACHE.contains_key(&ip_lockout_key)
					|| AUTH_LOCKOUT_CACHE.contains_key(&user_lockout_key)
				{
					record_auth_attempt(metrics.as_ref(), "rate_limited");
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

				let user_details = if let Some(cached) = SUBSONIC_USER_CACHE.get(&username) {
					if let Some(ref metrics) = metrics {
						metrics.record_cache_access(
							"subsonic_user_details",
							"hit",
							SUBSONIC_USER_CACHE.entry_count(),
						);
					}
					Some(cached)
				} else {
					if let Some(ref metrics) = metrics {
						metrics.record_cache_access(
							"subsonic_user_details",
							"miss",
							SUBSONIC_USER_CACHE.entry_count(),
						);
					}
					if let Some(ref db) = db {
						match db.get_user_details(&username).await {
							Ok(Some(details)) => {
								SUBSONIC_USER_CACHE.insert(username.clone(), details.clone());
								Some(details)
							}
							Ok(None) => None,
							Err(error) => {
								tracing::error!(
									%error,
									%username,
									"Failed to load Subsonic user details"
								);
								record_auth_attempt(metrics.as_ref(), "db_error");
								return Ok(subsonic_error_response(
									req,
									0,
									"Internal server error",
								));
							}
						}
					} else {
						None
					}
				};

				let mut authenticated = false;
				let mut use_playlists = true;
				let mut use_favorites = true;
				let mut use_event_batch = false;

				if let Some((_, enc_password, up, uf, ueb)) = user_details {
					use_playlists = up;
					use_favorites = uf;
					use_event_batch = ueb;
					match crypto::decrypt_string(&enc_password) {
						Ok(plain_password) => {
							authenticated = verify_credentials(
								&plain_password,
								p.as_deref(),
								t.as_deref(),
								s.as_deref(),
							);
						}
						Err(error) => {
							tracing::error!(
								%error,
								%username,
								"Failed to decrypt Subsonic user password"
							);
						}
					}
				}

				if !authenticated {
					let ip_allowed = AUTH_FAILURE_IP_LIMITER.check_and_increment(&peer_key);
					let user_allowed = AUTH_FAILURE_USER_LIMITER.check_and_increment(&user_key);
					if !ip_allowed {
						AUTH_LOCKOUT_CACHE.insert(ip_lockout_key, ());
					}
					if !user_allowed {
						AUTH_LOCKOUT_CACHE.insert(user_lockout_key, ());
					}
					if !ip_allowed || !user_allowed {
						record_auth_attempt(metrics.as_ref(), "rate_limited");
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
					record_auth_attempt(metrics.as_ref(), "invalid_credentials");
					tracing::warn!(username = %username, "Subsonic authentication failure");
					return Ok(subsonic_error_response(
						req,
						40,
						"Wrong username or password",
					));
				}

				AUTH_FAILURE_USER_LIMITER.clear(&user_key);

				if use_favorites
					&& let Some(db) = &db
					&& crate::tidal::favorites::LOCAL_FAVORITE_CACHE
						.get(&username)
						.is_none() && let Ok(favs) = db.get_all_local_favorites_map(&username).await
				{
					crate::tidal::favorites::set_local_favorites_map(&username, favs);
				}

				let visibility = if let Some(cached) =
					crate::api::subsonic::visibility::get_cached_visibility_policy(&username)
				{
					cached
				} else if let Some(db) = &db {
					let blocked = match db.list_blocked_entities(&username).await {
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

				let tidal_api = if let Some(manager) = manager {
					match manager.get_client_for_subsonic_user(&username).await {
						Ok(session) => TidalApi::new(session, true),
						Err(error) => {
							tracing::warn!(
								%error,
								%username,
								"Tidal client unavailable for Subsonic user"
							);
							record_auth_attempt(metrics.as_ref(), "tidal_unavailable");
							return Ok(subsonic_error_response(
								req,
								0,
								"Tidal account unavailable",
							));
						}
					}
				} else {
					record_auth_attempt(metrics.as_ref(), "tidal_unavailable");
					return Ok(subsonic_error_response(
						req,
						0,
						"Tidal client manager not available",
					));
				};

				req.extensions_mut().insert(SubsonicContext {
					user: username,
					format,
					tidal_api,
					use_playlists,
					use_favorites,
					use_event_batch,
					visibility,
				});
				record_auth_attempt(metrics.as_ref(), "success");

				service
					.call(req)
					.await
					.map(ServiceResponse::map_into_left_body)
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
	use std::net::{IpAddr, Ipv4Addr, SocketAddr};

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

		// Credentials + f=json supplied purely in application/x-www-form-urlencoded body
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
		// Code 40 (not 10) proves u and p were extracted from the POST form body, and JSON proves f=json was merged.
		assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);

		// URL query string + form body merged and forwarded to QsQuery handler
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

		// Oversized form body rejected with Subsonic error code 10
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

		// Plaintext
		assert!(verify_credentials(password, Some(password), None, None));
		assert!(!verify_credentials(password, Some("wrong"), None, None));

		// Token + salt (lowercase and uppercase hex)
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

		// Hex-encoded enc:<hex> (lowercase and uppercase hex, invalid hex, invalid utf-8)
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

		// Empty stored password never authenticates
		assert!(!verify_credentials("", Some(""), None, None));
		assert!(!verify_credentials("", Some("enc:"), None, None));
	}

	#[::core::prelude::v1::test]
	fn test_subsonic_user_cache_invalidation() {
		let user = "cache-invalidation-test-user";
		invalidate_subsonic_user_cache(user);
		assert!(SUBSONIC_USER_CACHE.get(user).is_none());

		SUBSONIC_USER_CACHE.insert(
			user.to_string(),
			(
				"tidal-1".to_string(),
				"enc-pw".to_string(),
				true,
				true,
				false,
			),
		);
		assert!(SUBSONIC_USER_CACHE.get(user).is_some());

		invalidate_subsonic_user_cache(user);
		assert!(SUBSONIC_USER_CACHE.get(user).is_none());
	}
}
