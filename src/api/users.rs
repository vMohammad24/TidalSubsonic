use std::sync::LazyLock;

use actix_web::{HttpRequest, HttpResponse, Responder, web};
use serde::{Deserialize, Serialize};
use validator::Validate;

use crate::tidal::manager::TidalClientManager;
use crate::util::crypto;
use crate::util::rate_limit::RateLimiter;
use crate::util::session::{UserInfo, extract_user_id};

pub const MAX_USERNAME_LEN: usize = 64;
pub const MAX_PASSWORD_LEN: usize = 128;

const ERR_USER_ID_NOT_FOUND: &str = r#"{"error":"User ID not found"}"#;
const ERR_NOT_OWNED: &str =
	r#"{"error":"User not found or does not belong to this Tidal account"}"#;

static CREATE_USER_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(10, 60));

pub(crate) fn check_create_user_rate_limit(tidal_user_id: &str) -> bool {
	CREATE_USER_LIMITER.check_and_increment(tidal_user_id)
}

pub(crate) fn validate_new_user_credentials<'a>(
	username: &'a str,
	password: &str,
) -> Result<&'a str, &'static str> {
	let trimmed_username = username.trim();
	if trimmed_username.is_empty() || password.is_empty() {
		return Err("Username and password are required");
	}
	if trimmed_username.chars().count() > MAX_USERNAME_LEN {
		return Err("Username must be at most 64 characters");
	}
	if password.chars().count() > MAX_PASSWORD_LEN {
		return Err("Password must be at most 128 characters");
	}
	Ok(trimmed_username)
}

pub fn config(cfg: &mut web::ServiceConfig) {
	cfg.route("/api/users", web::get().to(get_users))
		.route("/api/users", web::post().to(create_user))
		.route("/api/users/features", web::post().to(update_features))
		.route("/api/users/delete", web::post().to(delete_user));
}

#[derive(Serialize)]
struct UsersListResp<'a> {
	users: &'a [UserInfo],
}

#[derive(Serialize)]
struct ErrorResp<'a> {
	error: &'a str,
}

#[derive(Serialize)]
struct ValidationErrorResp {
	error: &'static str,
	details: String,
}

#[derive(Serialize)]
struct CreatedUserResp<'a> {
	success: bool,
	user: CreatedUserInfo<'a>,
}

#[derive(Serialize)]
struct CreatedUserInfo<'a> {
	username: &'a str,
	#[serde(rename = "tidalUserId")]
	tidal_user_id: &'a str,
	#[serde(rename = "usePlaylists")]
	use_playlists: bool,
	#[serde(rename = "useFavorites")]
	use_favorites: bool,
}

#[derive(Deserialize, Validate)]
struct CreateUserReq {
	#[validate(length(min = 1, max = 64))]
	username: Option<String>,
	#[validate(length(min = 1, max = 128))]
	password: Option<String>,
}

#[derive(Deserialize)]
struct UpdateFeaturesReq {
	username: Option<String>,
	feature: Option<String>,
	enabled: Option<bool>,
}

#[derive(Deserialize)]
struct DeleteUserReq {
	username: Option<String>,
}

async fn get_users(req: HttpRequest, manager: web::Data<TidalClientManager>) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.content_type("application/json")
			.body(ERR_USER_ID_NOT_FOUND);
	};

	let users = crate::util::session::get_users_info(&tidal_user_id, &manager.db).await;
	HttpResponse::Ok().json(UsersListResp { users: &users })
}

async fn create_user(
	req_body: web::Json<CreateUserReq>,
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.content_type("application/json")
			.body(ERR_USER_ID_NOT_FOUND);
	};
	if !check_create_user_rate_limit(&tidal_user_id) {
		return HttpResponse::TooManyRequests()
			.content_type("application/json")
			.body(r#"{"error":"Rate limit exceeded"}"#);
	}
	if let Err(errors) = req_body.validate() {
		return HttpResponse::BadRequest().json(ValidationErrorResp {
			error: "Input validation failed",
			details: errors.to_string(),
		});
	}

	let Some(raw_username) = &req_body.username else {
		return HttpResponse::BadRequest()
			.content_type("application/json")
			.body(r#"{"error":"Username and password are required"}"#);
	};

	let Some(password) = &req_body.password else {
		return HttpResponse::BadRequest()
			.content_type("application/json")
			.body(r#"{"error":"Username and password are required"}"#);
	};

	let username = match validate_new_user_credentials(raw_username, password) {
		Ok(username) => username,
		Err(msg) => {
			return HttpResponse::BadRequest().json(ErrorResp { error: msg });
		}
	};

	let encrypted_password = match crypto::encrypt_string(password) {
		Ok(enc) => Some(enc),
		Err(e) => {
			tracing::error!(error = %e, "Failed to encrypt password");
			return HttpResponse::InternalServerError()
				.content_type("application/json")
				.body(r#"{"error":"Failed to encrypt password"}"#);
		}
	};

	if manager
		.db
		.create_user(
			username,
			&tidal_user_id,
			encrypted_password.as_deref(),
			true,
			true,
			true,
		)
		.await
		.is_err()
	{
		return HttpResponse::Conflict()
			.content_type("application/json")
			.body(r#"{"error":"Username already exists"}"#);
	}

	HttpResponse::Created().json(CreatedUserResp {
		success: true,
		user: CreatedUserInfo {
			username,
			tidal_user_id: &tidal_user_id,
			use_playlists: true,
			use_favorites: true,
		},
	})
}

async fn update_features(
	req_body: web::Json<UpdateFeaturesReq>,
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.content_type("application/json")
			.body(ERR_USER_ID_NOT_FOUND);
	};

	let (Some(username), Some(feature), Some(enabled)) =
		(&req_body.username, &req_body.feature, req_body.enabled)
	else {
		return HttpResponse::BadRequest()
			.content_type("application/json")
			.body(r#"{"error":"Missing username, feature, or enabled flag"}"#);
	};

	let flags = match feature.as_str() {
		"usePlaylists" => Some((Some(enabled), None, None)),
		"useFavorites" => Some((None, Some(enabled), None)),
		"useEventBatch" => Some((None, None, Some(enabled))),
		_ => None,
	};

	let Some((use_playlists, use_favorites, use_event_batch)) = flags else {
		if !manager
			.db
			.verify_user_ownership(username, &tidal_user_id)
			.await
			.unwrap_or(false)
		{
			return HttpResponse::Forbidden()
				.content_type("application/json")
				.body(ERR_NOT_OWNED);
		}
		return HttpResponse::BadRequest()
			.content_type("application/json")
			.body(r#"{"error":"Invalid feature flag"}"#);
	};

	let updated = manager
		.db
		.update_user_feature_flags_for_owner(
			username,
			&tidal_user_id,
			use_playlists,
			use_favorites,
			use_event_batch,
		)
		.await
		.unwrap_or(false);
	if !updated {
		return HttpResponse::Forbidden()
			.content_type("application/json")
			.body(ERR_NOT_OWNED);
	}

	crate::api::subsonic::middleware::invalidate_subsonic_user_cache(username);
	if use_playlists == Some(false) {
		manager.preload_remote_mixes(&tidal_user_id).await;
	}
	HttpResponse::Ok()
		.content_type("application/json")
		.body(r#"{"success":true}"#)
}

async fn delete_user(
	req_body: web::Json<DeleteUserReq>,
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.content_type("application/json")
			.body(ERR_USER_ID_NOT_FOUND);
	};

	let Some(username) = &req_body.username else {
		return HttpResponse::BadRequest()
			.content_type("application/json")
			.body(r#"{"error":"Username is required"}"#);
	};

	match manager
		.db
		.delete_user_for_owner(username, &tidal_user_id)
		.await
	{
		Ok(true) => {
			crate::api::subsonic::middleware::invalidate_subsonic_user_cache(username);
			manager.invalidate_subsonic_user(username).await;
			HttpResponse::Ok()
				.content_type("application/json")
				.body(r#"{"success":true}"#)
		}
		Ok(false) => HttpResponse::Forbidden()
			.content_type("application/json")
			.body(ERR_NOT_OWNED),
		Err(error) => {
			tracing::error!(%error, %username, "Failed to delete user");
			HttpResponse::Ok()
				.content_type("application/json")
				.body(r#"{"success":false}"#)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn validate_new_user_credentials_enforces_length_bounds() {
		assert_eq!(
			validate_new_user_credentials("  alice  ", "secret"),
			Ok("alice")
		);
		assert!(validate_new_user_credentials("   ", "secret").is_err());
		assert!(validate_new_user_credentials("alice", "").is_err());

		let max_user = "a".repeat(MAX_USERNAME_LEN);
		let over_user = "a".repeat(MAX_USERNAME_LEN + 1);
		assert_eq!(
			validate_new_user_credentials(&max_user, "pass"),
			Ok(max_user.as_str())
		);
		assert!(validate_new_user_credentials(&over_user, "pass").is_err());

		let max_pass = "p".repeat(MAX_PASSWORD_LEN);
		let over_pass = "p".repeat(MAX_PASSWORD_LEN + 1);
		assert_eq!(
			validate_new_user_credentials("alice", &max_pass),
			Ok("alice")
		);
		assert!(validate_new_user_credentials("alice", &over_pass).is_err());
	}
}
