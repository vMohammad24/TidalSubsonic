use std::sync::LazyLock;
use std::time::Duration as StdDuration;

use actix_session::Session;
use actix_web::cookie::{Cookie, SameSite, time::Duration as CookieDuration};
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use askama::Template;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use chrono::{Duration, Utc};
use moka::sync::Cache;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::DbManager;
use crate::tidal::manager::TidalClientManager;
use crate::util::rate_limit::{RateLimiter, client_peer_key_buf};
use crate::util::session::{
	SessionTokenHash, WEB_SESSION_COOKIE, generate_session_token, is_secure_request, set_flash,
};

const WEB_SESSION_TTL_DAYS: i64 = 30;
const MAX_DEVICE_AUTH_SESSIONS: u64 = 1_024;
const DEVICE_AUTH_TTL_SECS: u64 = 900;

#[derive(Clone, Serialize, Deserialize)]
pub struct DeviceAuthSession {
	#[serde(rename = "deviceCode")]
	pub device_code: String,
	#[serde(rename = "userCode")]
	pub user_code: String,
	#[serde(rename = "verificationUri")]
	pub verification_uri: String,
	#[serde(rename = "verificationUriComplete")]
	pub verification_uri_complete: String,
	#[serde(rename = "expiresAt")]
	pub expires_at: u64,
	pub interval: u64,
	pub status: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

pub type DeviceAuthStore = Cache<String, DeviceAuthSession>;

static SESSION_STORE: LazyLock<DeviceAuthStore> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(MAX_DEVICE_AUTH_SESSIONS)
		.time_to_live(StdDuration::from_secs(DEVICE_AUTH_TTL_SECS))
		.build()
});

static LOGIN_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(5, 60));
static AUTH_STATUS_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(30, 60));
static DATA_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(2, 86400));

#[derive(Template)]
#[template(path = "login.html")]
pub struct LoginTemplate<'a> {
	pub auth_session_id: &'a str,
	pub user_code: &'a str,
	pub verification_uri: &'a str,
	pub verification_uri_complete: &'a str,
	pub expires_in_minutes: u64,
	pub error: Option<&'a str>,
}

#[derive(Serialize)]
struct AuthStatusResp<'a> {
	status: &'a str,
	#[serde(skip_serializing_if = "Option::is_none")]
	error: Option<&'a str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	message: Option<&'a str>,
	#[serde(rename = "userId", skip_serializing_if = "Option::is_none")]
	user_id: Option<&'a str>,
}

pub fn config(cfg: &mut web::ServiceConfig) {
	cfg.route("/login", web::get().to(initiate_login))
		.route("/auth/status", web::get().to(check_auth_status))
		.service(web::resource("/logout").route(web::post().to(logout)))
		.route("/delete_account", web::post().to(delete_account))
		.route("/request_data", web::post().to(request_data));
}

fn session_cookie(value: String, secure: bool) -> Cookie<'static> {
	Cookie::build(WEB_SESSION_COOKIE, value)
		.path("/")
		.http_only(true)
		.secure(secure)
		.same_site(SameSite::Strict)
		.max_age(CookieDuration::days(WEB_SESSION_TTL_DAYS))
		.finish()
}

fn clear_session_cookie(secure: bool) -> Cookie<'static> {
	let mut cookie = session_cookie(String::new(), secure);
	cookie.make_removal();
	cookie
}

pub(crate) fn sanitize_filename_component(input: &str, fallback: &str) -> String {
	let mut out = String::with_capacity(input.len().min(64));
	for ch in input.chars() {
		if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
			out.push(ch);
		} else if ch == '.' {
			if !out.ends_with('.') {
				out.push('.');
			}
		} else if !out.ends_with('_') {
			out.push('_');
		}
		if out.len() >= 64 {
			break;
		}
	}
	let trimmed_end = out.trim_end_matches(['_', '.']).len();
	out.truncate(trimmed_end);
	let trimmed_start = out.len() - out.trim_start_matches(['_', '.']).len();
	if trimmed_start > 0 {
		out.drain(..trimmed_start);
	}
	if out.is_empty() {
		fallback.to_string()
	} else {
		out
	}
}

pub(crate) fn data_export_content_disposition(username: &str, host: &str) -> String {
	let safe_user = sanitize_filename_component(username, "user");
	let safe_host = sanitize_filename_component(host, "server");
	format!("attachment; filename=\"tss_data_{safe_user}_on_{safe_host}.zip\"")
}

async fn initiate_login(
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
	store: Option<web::Data<DeviceAuthStore>>,
) -> impl Responder {
	let client_ip = client_peer_key_buf(&req);
	if !LOGIN_LIMITER.check_and_increment(client_ip.as_str()) {
		return HttpResponse::TooManyRequests()
			.body("Too many login attempts. Please try again later.");
	}

	let ui_client = manager.get_global_client();
	match ui_client.device_authorization().await {
		Ok(device_auth) => {
			let now = Utc::now().timestamp() as u64;
			let auth_attempt_id = Uuid::new_v4().to_string();
			let expires_at = now + device_auth.expires_in;

			let response = render_login_template(LoginTemplate {
				auth_session_id: &auth_attempt_id,
				user_code: &device_auth.user_code,
				verification_uri: &device_auth.verification_uri,
				verification_uri_complete: &device_auth.verification_uri_complete,
				expires_in_minutes: device_auth.expires_in / 60,
				error: None,
			});

			let store_ref = store
				.as_ref()
				.map(web::Data::get_ref)
				.unwrap_or_else(|| &*SESSION_STORE);
			store_ref.insert(
				auth_attempt_id,
				DeviceAuthSession {
					device_code: device_auth.device_code,
					user_code: device_auth.user_code,
					verification_uri: device_auth.verification_uri,
					verification_uri_complete: device_auth.verification_uri_complete,
					expires_at,
					interval: device_auth.interval,
					status: "pending".to_string(),
					error: None,
				},
			);

			response
		}
		Err(e) => {
			tracing::error!(error = %e, "Failed to start authorization");
			render_login_template(LoginTemplate {
				auth_session_id: "",
				user_code: "",
				verification_uri: "",
				verification_uri_complete: "",
				expires_in_minutes: 0,
				error: Some("Failed to start Tidal authorization. Please try again."),
			})
		}
	}
}

fn render_login_template(template: LoginTemplate<'_>) -> HttpResponse {
	match template.render() {
		Ok(html) => HttpResponse::Ok().content_type("text/html").body(html),
		Err(e) => {
			tracing::error!(error = %e, "Template error");
			HttpResponse::InternalServerError().body("Internal Server Error")
		}
	}
}

#[derive(Deserialize)]
struct AuthStatusQuery {
	#[serde(rename = "sessionId")]
	session_id: Option<String>,
}

async fn check_auth_status(
	req: HttpRequest,
	query: web::Query<AuthStatusQuery>,
	manager: web::Data<TidalClientManager>,
	store: Option<web::Data<DeviceAuthStore>>,
) -> impl Responder {
	let client_ip = client_peer_key_buf(&req);
	if !AUTH_STATUS_LIMITER.check_and_increment(client_ip.as_str()) {
		return HttpResponse::TooManyRequests()
			.content_type("application/json")
			.body(r#"{"status":"error","error":"Too many status checks. Please slow down."}"#);
	}

	let q = query.into_inner();
	let Some(session_id) = q.session_id else {
		return HttpResponse::Ok()
			.content_type("application/json")
			.body(r#"{"status":"failed","error":"Invalid or expired session"}"#);
	};

	let store_ref = store
		.as_ref()
		.map(web::Data::get_ref)
		.unwrap_or_else(|| &*SESSION_STORE);
	let Some(mut auth_attempt) = store_ref.get(&session_id) else {
		return HttpResponse::Ok()
			.content_type("application/json")
			.body(r#"{"status":"failed","error":"Invalid or expired session"}"#);
	};

	let now = Utc::now().timestamp() as u64;
	if now > auth_attempt.expires_at {
		store_ref.invalidate(&session_id);
		return HttpResponse::Ok().content_type("application/json").body(
			r#"{"status":"expired","message":"Authorization session has expired. Please try again."}"#,
		);
	}

	if auth_attempt.status != "pending" {
		let message = if auth_attempt.status == "complete" {
			"Authorization successful!"
		} else {
			"Authorization failed."
		};
		return HttpResponse::Ok().json(AuthStatusResp {
			status: &auth_attempt.status,
			error: auth_attempt.error.as_deref(),
			message: Some(message),
			user_id: None,
		});
	}

	let mut temp_session = manager.new_ephemeral_session();
	match temp_session
		.poll_device_authorization(&auth_attempt.device_code)
		.await
	{
		Ok(token_resp) => {
			if let Some(user_id) = temp_session.user_id {
				let user_id_str = user_id.to_string();
				let token_expiry = temp_session
					.options
					.read()
					.unwrap_or_else(|e| e.into_inner())
					.token_expiry;
				if let Err(e) = manager
					.save_tokens_for_tidal_user(
						&user_id_str,
						token_resp.access_token,
						token_resp.refresh_token,
						token_expiry,
					)
					.await
				{
					tracing::error!(
						user_id = %user_id_str,
						error = %e,
						"Failed to persist Tidal tokens after authorization"
					);
					auth_attempt.status = "failed".to_string();
					auth_attempt.error =
						Some("Failed to get user info after authorization".to_string());
					store_ref.insert(session_id, auth_attempt);
					return HttpResponse::Ok().content_type("application/json").body(
						r#"{"status":"failed","error":"Failed to get user info after authorization"}"#,
					);
				}

				let profile_res = temp_session
					.request::<crate::tidal::models::UserProfile>(
						reqwest::Method::GET,
						&format!("/users/{}", user_id),
						None,
						None,
						crate::tidal::session::ApiVersion::V1,
					)
					.await;

				let display_name_owned = match profile_res {
					Ok(profile) => profile.username.or(profile.email).or(profile.first_name),
					Err(_) => None,
				};
				let display_name = display_name_owned.as_deref().unwrap_or(&user_id_str);

				if let Err(e) = manager.db.delete_expired_web_sessions().await {
					tracing::warn!(error = %e, "Failed to prune expired web sessions");
				}

				let session_token = generate_session_token();
				let token_hash = SessionTokenHash::from_token(&session_token);
				let expires_at = Utc::now() + Duration::days(WEB_SESSION_TTL_DAYS);

				if let Err(e) = manager
					.db
					.save_web_session(token_hash.as_str(), &user_id_str, display_name, expires_at)
					.await
				{
					tracing::error!(
						user_id = %user_id_str,
						error = %e,
						"Failed to save web session"
					);
					auth_attempt.status = "failed".to_string();
					auth_attempt.error = Some("Failed to save web session".to_string());
					store_ref.insert(session_id, auth_attempt);
					return HttpResponse::Ok()
						.content_type("application/json")
						.body(r#"{"status":"failed","error":"Failed to save web session"}"#);
				}

				auth_attempt.status = "complete".to_string();
				store_ref.insert(session_id, auth_attempt);

				let secure = is_secure_request(&req);
				HttpResponse::Ok()
					.cookie(session_cookie(session_token, secure))
					.json(AuthStatusResp {
						status: "complete",
						error: None,
						message: Some("Authorization successful!"),
						user_id: Some(&user_id_str),
					})
			} else {
				auth_attempt.status = "failed".to_string();
				auth_attempt.error =
					Some("Failed to get user info after authorization".to_string());
				store_ref.insert(session_id, auth_attempt);
				HttpResponse::Ok().content_type("application/json").body(
					r#"{"status":"failed","error":"Failed to get user info after authorization"}"#,
				)
			}
		}
		Err(crate::tidal::error::TidalError::Authentication(msg))
			if msg == "authorization_pending" =>
		{
			HttpResponse::Ok().content_type("application/json").body(
				r#"{"status":"pending","message":"Waiting for user to complete authorization"}"#,
			)
		}
		Err(crate::tidal::error::TidalError::Authentication(msg))
			if msg == "expired_token" || msg == "access_denied" =>
		{
			let response = HttpResponse::Ok().json(AuthStatusResp {
				status: "failed",
				error: Some(&msg),
				message: None,
				user_id: None,
			});
			auth_attempt.status = "failed".to_string();
			auth_attempt.error = Some(msg);
			store_ref.insert(session_id, auth_attempt);
			response
		}
		Err(e) => {
			tracing::error!(error = %e, "Server error checking authorization status");
			HttpResponse::Ok().content_type("application/json").body(
				r#"{"status":"error","message":"An internal server error occurred while verifying authorization status."}"#,
			)
		}
	}
}

async fn logout(req: HttpRequest, db: web::Data<DbManager>) -> impl Responder {
	if let Some(cookie) = req.cookie(WEB_SESSION_COOKIE) {
		let token_hash = SessionTokenHash::from_token(cookie.value());
		if let Err(e) = db.delete_web_session(token_hash.as_str()).await {
			tracing::error!(error = %e, "Failed to delete web session");
		}
	}
	let secure = is_secure_request(&req);
	HttpResponse::SeeOther()
		.cookie(clear_session_cookie(secure))
		.append_header(("Location", "/?notice=logged_out"))
		.finish()
}

async fn delete_account(
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	if let Some(cookie) = req.cookie(WEB_SESSION_COOKIE) {
		let token_hash = SessionTokenHash::from_token(cookie.value());
		if let Ok(Some((tidal_user_id, _))) = manager.db.get_web_session(token_hash.as_str()).await
		{
			if let Err(e) = manager
				.db
				.delete_web_sessions_for_tidal_user(&tidal_user_id)
				.await
			{
				tracing::error!(
					user_id = %tidal_user_id,
					error = %e,
					"Failed to delete web sessions for user"
				);
			}
			if let Err(e) = manager.clear_tokens_for_tidal_user(&tidal_user_id).await {
				tracing::error!(
					user_id = %tidal_user_id,
					error = %e,
					"Failed to clear tokens for user"
				);
			}
		}
	}

	let secure = is_secure_request(&req);
	HttpResponse::SeeOther()
		.cookie(clear_session_cookie(secure))
		.append_header(("Location", "/?notice=account_deleted"))
		.finish()
}

async fn request_data(
	req: HttpRequest,
	session: Session,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(cookie) = req.cookie(WEB_SESSION_COOKIE) else {
		return HttpResponse::Unauthorized().finish();
	};
	let token_hash = SessionTokenHash::from_token(cookie.value());

	let (tidal_user_id, username) = match manager.db.get_web_session(token_hash.as_str()).await {
		Ok(Some(data)) => data,
		_ => return HttpResponse::Unauthorized().finish(),
	};
	if !DATA_LIMITER.check_and_increment(&tidal_user_id) {
		return HttpResponse::TooManyRequests().body("Rate limit exceeded for data requests.");
	}

	let stored_tokens = match manager.db.get_tokens_by_tidal_id(&tidal_user_id).await {
		Ok(Some(tokens)) => tokens,
		Err(e) => {
			tracing::error!(
				user_id = %tidal_user_id,
				error = %e,
				"Failed to retrieve tokens for user"
			);
			return HttpResponse::InternalServerError().finish();
		}
		Ok(None) => {
			tracing::warn!(user_id = %tidal_user_id, "Tokens not found for user");
			return HttpResponse::InternalServerError().finish();
		}
	};

	if let Some(last_request) = stored_tokens.last_data_request {
		let cooldown = Duration::days(30);
		if Utc::now() < last_request + cooldown {
			let next_available = last_request + cooldown;
			let days_left = (next_available - Utc::now()).num_days().max(1);
			let day_label = if days_left == 1 { "day" } else { "days" };
			set_flash(
				&session,
				"error",
				&format!(
					"You requested your data on {}. You can request it again in {} {}.",
					last_request.format("%d/%m/%Y"),
					days_left,
					day_label
				),
			);
			return HttpResponse::SeeOther()
				.append_header(("Location", "/?error=data_request_cooldown"))
				.finish();
		}
	}

	let (users_res, play_queues_res) = tokio::join!(
		manager.db.get_all_users_export_data(&tidal_user_id),
		manager.db.get_play_queues_for_tidal_user(&tidal_user_id),
	);
	let users_data = match users_res {
		Ok(data) => data,
		Err(e) => {
			tracing::error!(
				user_id = %tidal_user_id,
				error = %e,
				"Failed to fetch export data"
			);
			return HttpResponse::InternalServerError().finish();
		}
	};
	let play_queues = play_queues_res.unwrap_or_default();

	let mut buffer = Vec::with_capacity(4096);
	let mut writer = ZipFileWriter::with_tokio(&mut buffer);

	{
		let profile_json = serde_json::to_vec_pretty(&users_data).unwrap_or_default();
		drop(users_data);
		let profile_entry = ZipEntryBuilder::new("profile.json".into(), Compression::Deflate);
		if let Err(e) = writer.write_entry_whole(profile_entry, &profile_json).await {
			tracing::error!(error = %e, "Failed to write profile.json to zip");
			return HttpResponse::InternalServerError().finish();
		}
	}

	{
		let play_queues_json = serde_json::to_vec_pretty(&play_queues).unwrap_or_default();
		drop(play_queues);
		let play_queues_entry =
			ZipEntryBuilder::new("play_queues.json".into(), Compression::Deflate);
		if let Err(e) = writer
			.write_entry_whole(play_queues_entry, &play_queues_json)
			.await
		{
			tracing::error!(error = %e, "Failed to write play_queues.json to zip");
			return HttpResponse::InternalServerError().finish();
		}
	}

	let (readme_content, content_disposition) = {
		let conn_info = req.connection_info();
		let host = conn_info.host();
		let readme_content = format!(
			"This ZIP file contains your personal data stored by the Tidal Subsonic Server hosted on {host}.\n\n\
			 - profile.json: Your account settings, linked Tidal ID, and feature flags.\n\
			 - play_queues.json: Your active listening state and queued tracks.\n\n\
			 NOTE:\n\
			 - Your Tidal credentials (access and refresh tokens) and Subsonic passwords are encrypted in our database and are not included in this export for security reasons.\n",
		);
		let content_disposition = data_export_content_disposition(&username, host);
		(readme_content, content_disposition)
	};
	{
		let readme_entry = ZipEntryBuilder::new("README.txt".into(), Compression::Deflate);
		if let Err(e) = writer
			.write_entry_whole(readme_entry, readme_content.as_bytes())
			.await
		{
			tracing::error!(error = %e, "Failed to write README.txt to zip");
			return HttpResponse::InternalServerError().finish();
		}
	}

	if let Err(e) = writer.close().await {
		tracing::error!(error = %e, "Failed to close zip writer");
		return HttpResponse::InternalServerError().finish();
	}

	if let Err(e) = manager.db.update_last_data_request(&tidal_user_id).await {
		tracing::error!(
			user = %tidal_user_id,
			error = %e,
			"Failed to update last_data_request for user"
		);
	}

	HttpResponse::Ok()
		.content_type("application/zip")
		.append_header(("Content-Disposition", content_disposition))
		.body(buffer)
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::{App, http::StatusCode, test as actix_test};
	use sqlx::postgres::PgPoolOptions;
	use std::net::{IpAddr, Ipv4Addr, SocketAddr};
	use std::sync::Arc;
	use tokio_util::sync::CancellationToken;

	#[test]
	fn sanitize_filename_component_removes_unsafe_chars() {
		assert_eq!(sanitize_filename_component("alice", "user"), "alice");
		assert_eq!(
			sanitize_filename_component("music.example.com:8080", "server"),
			"music.example.com_8080"
		);
		assert_eq!(
			sanitize_filename_component("bad\"\r\nX-Injected: 1", "user"),
			"bad_X-Injected_1"
		);
		assert_eq!(
			sanitize_filename_component("../../etc/passwd", "user"),
			"etc_passwd"
		);
		assert_eq!(sanitize_filename_component("   \r\n\"/", "user"), "user");
		assert_eq!(sanitize_filename_component("日本語", "user"), "user");

		let long = "a".repeat(100);
		assert_eq!(sanitize_filename_component(&long, "user").len(), 64);
	}

	#[test]
	fn data_export_content_disposition_is_ascii_safe() {
		let header =
			data_export_content_disposition("user\"name\r\n/evil", "host:443/\r\nSet-Cookie: a=b");
		assert!(header.is_ascii());
		assert!(!header.contains('\r'));
		assert!(!header.contains('\n'));
		assert!(!header.contains('/'));
		assert!(!header.contains('\\'));
		assert_eq!(
			header,
			"attachment; filename=\"tss_data_user_name_evil_on_host_443_Set-Cookie_a_b.zip\""
		);
		assert!(actix_web::http::header::HeaderValue::from_str(&header).is_ok());
	}

	#[test]
	fn web_session_cookie_respects_secure_flag_and_attributes() {
		let secure_cookie = session_cookie("tok".to_string(), true);
		assert_eq!(secure_cookie.name(), WEB_SESSION_COOKIE);
		assert_eq!(secure_cookie.path(), Some("/"));
		assert_eq!(secure_cookie.http_only(), Some(true));
		assert_eq!(secure_cookie.secure(), Some(true));
		assert_eq!(secure_cookie.same_site(), Some(SameSite::Strict));
		assert_eq!(secure_cookie.max_age(), Some(CookieDuration::days(30)));

		let plain_cookie = session_cookie("tok".to_string(), false);
		assert_eq!(plain_cookie.secure(), Some(false));

		let cleared = clear_session_cookie(false);
		assert_eq!(cleared.secure(), Some(false));
		assert_eq!(cleared.max_age(), Some(CookieDuration::ZERO));
	}

	#[actix_web::test]
	async fn get_logout_is_not_allowed_and_post_logout_redirects() {
		let pool = PgPoolOptions::new()
			.connect_lazy("postgres://user:pass@127.0.0.1:1/db")
			.expect("lazy pool");
		let app = actix_test::init_service(
			App::new()
				.app_data(web::Data::new(DbManager { pool }))
				.configure(config),
		)
		.await;

		let get_req = actix_test::TestRequest::get().uri("/logout").to_request();
		let get_resp = actix_test::call_service(&app, get_req).await;
		assert_eq!(get_resp.status(), StatusCode::METHOD_NOT_ALLOWED);

		let post_req = actix_test::TestRequest::post().uri("/logout").to_request();
		let post_resp = actix_test::call_service(&app, post_req).await;
		assert_eq!(post_resp.status(), StatusCode::SEE_OTHER);
		assert_eq!(
			post_resp
				.headers()
				.get("Location")
				.and_then(|v| v.to_str().ok()),
			Some("/?notice=logged_out")
		);
	}

	#[actix_web::test]
	async fn auth_status_is_rate_limited_per_client_ip() {
		let _lock = crate::tidal::manager::GLOBAL_CONFIG_TEST_LOCK.lock().await;
		let pool = PgPoolOptions::new()
			.connect_lazy("postgres://user:pass@127.0.0.1:1/db")
			.expect("lazy pool");
		let db = Arc::new(DbManager { pool });
		let cancel = CancellationToken::new();
		let metrics = crate::metrics::Metrics::new(false).expect("metrics");
		let app_config = crate::config::AppConfig::from_env();
		let (manager, handle) =
			TidalClientManager::new(&app_config, None, db, cancel.clone(), metrics);

		let app = actix_test::init_service(
			App::new()
				.app_data(web::Data::new(manager))
				.configure(config),
		)
		.await;

		let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77)), 12345);
		for _ in 0..30 {
			let req = actix_test::TestRequest::get()
				.uri("/auth/status?sessionId=unknown")
				.peer_addr(peer)
				.to_request();
			let resp = actix_test::call_service(&app, req).await;
			assert_eq!(resp.status(), StatusCode::OK);
		}

		let limited_req = actix_test::TestRequest::get()
			.uri("/auth/status?sessionId=unknown")
			.peer_addr(peer)
			.to_request();
		let limited_resp = actix_test::call_service(&app, limited_req).await;
		assert_eq!(limited_resp.status(), StatusCode::TOO_MANY_REQUESTS);

		cancel.cancel();
		let _ = handle.await;
	}
}
