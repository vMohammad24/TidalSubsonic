use std::sync::LazyLock;

use actix_web::{HttpRequest, HttpResponse, Responder, web};
use serde::{Deserialize, Serialize};
use validator::Validate;

use crate::tidal::manager::TidalClientManager;
use crate::util::crypto;
use crate::util::rate_limit::RateLimiter;
use crate::util::session::extract_user_id;

pub const MAX_USERNAME_LEN: usize = 64;
pub const MAX_PASSWORD_LEN: usize = 128;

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
struct UserResponse {
	username: String,
	#[serde(rename = "listenBrainzUsername")]
	listenbrainz_username: Option<String>,
	#[serde(rename = "usePlaylists")]
	use_playlists: bool,
	#[serde(rename = "useFavorites")]
	use_favorites: bool,
	#[serde(rename = "useEventBatch")]
	use_event_batch: bool,
	scrobbles: i64,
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
			.json(serde_json::json!({ "error": "User ID not found" }));
	};

	let users = crate::util::session::get_users_info(&tidal_user_id, &manager.db).await;
	let users_with_details: Vec<_> = users
		.into_iter()
		.map(|u| UserResponse {
			username: u.username,
			listenbrainz_username: u.listenbrainz_username,
			use_playlists: u.use_playlists,
			use_favorites: u.use_favorites,
			use_event_batch: u.use_event_batch,
			scrobbles: u.scrobbles,
		})
		.collect();

	HttpResponse::Ok().json(serde_json::json!({ "users": users_with_details }))
}

async fn create_user(
	req_body: web::Json<CreateUserReq>,
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.json(serde_json::json!({ "error": "User ID not found" }));
	};
	if !check_create_user_rate_limit(&tidal_user_id) {
		return HttpResponse::TooManyRequests().json(serde_json::json!({
			"error": "Rate limit exceeded"
		}));
	}
	if let Err(errors) = req_body.validate() {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"error": "Input validation failed",
			"details": errors.to_string()
		}));
	}

	let Some(raw_username) = &req_body.username else {
		return HttpResponse::BadRequest()
			.json(serde_json::json!({ "error": "Username and password are required" }));
	};

	let Some(password) = &req_body.password else {
		return HttpResponse::BadRequest()
			.json(serde_json::json!({ "error": "Username and password are required" }));
	};

	let username = match validate_new_user_credentials(raw_username, password) {
		Ok(username) => username,
		Err(msg) => {
			return HttpResponse::BadRequest().json(serde_json::json!({ "error": msg }));
		}
	};

	let encrypted_password = match crypto::encrypt_string(password) {
		Ok(enc) => Some(enc),
		Err(e) => {
			tracing::error!(error = %e, "Failed to encrypt password");
			return HttpResponse::InternalServerError()
				.json(serde_json::json!({ "error": "Failed to encrypt password" }));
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
			.json(serde_json::json!({ "error": "Username already exists" }));
	}

	HttpResponse::Created().json(serde_json::json!({
		"success": true,
		"user": {
			"username": username,
			"tidalUserId": tidal_user_id,
			"usePlaylists": true,
			"useFavorites": true
		}
	}))
}

async fn update_features(
	req_body: web::Json<UpdateFeaturesReq>,
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.json(serde_json::json!({ "error": "User ID not found" }));
	};

	let (Some(username), Some(feature), Some(enabled)) =
		(&req_body.username, &req_body.feature, req_body.enabled)
	else {
		return HttpResponse::BadRequest()
			.json(serde_json::json!({ "error": "Missing username, feature, or enabled flag" }));
	};

	if !manager
		.db
		.verify_user_ownership(username, &tidal_user_id)
		.await
		.unwrap_or(false)
	{
		return HttpResponse::Forbidden().json(
			serde_json::json!({ "error": "User not found or does not belong to this Tidal account" }),
		);
	}

	let (_, _, mut use_playlists, mut use_favorites, mut use_event_batch) =
		match manager.db.get_user_details(username).await {
			Ok(Some(d)) => d,
			_ => {
				return HttpResponse::Forbidden().json(
					serde_json::json!({ "error": "User not found or does not belong to this Tidal account" }),
				);
			}
		};

	if feature == "usePlaylists" {
		use_playlists = enabled;
	} else if feature == "useFavorites" {
		use_favorites = enabled;
	} else if feature == "useEventBatch" {
		use_event_batch = enabled;
	} else {
		return HttpResponse::BadRequest()
			.json(serde_json::json!({ "error": "Invalid feature flag" }));
	}

	let success = manager
		.db
		.update_user_feature_flags(username, use_playlists, use_favorites, use_event_batch)
		.await
		.unwrap_or(false);
	if success {
		crate::api::subsonic::middleware::invalidate_subsonic_user_cache(username);
	}
	HttpResponse::Ok().json(serde_json::json!({ "success": success }))
}

async fn delete_user(
	req_body: web::Json<DeleteUserReq>,
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.json(serde_json::json!({ "error": "User ID not found" }));
	};

	let Some(username) = &req_body.username else {
		return HttpResponse::BadRequest()
			.json(serde_json::json!({ "error": "Username is required" }));
	};

	if !manager
		.db
		.verify_user_ownership(username, &tidal_user_id)
		.await
		.unwrap_or(false)
	{
		return HttpResponse::Forbidden().json(
			serde_json::json!({ "error": "User not found or does not belong to this Tidal account" }),
		);
	}

	let success = manager.db.delete_user(username).await.is_ok();
	if success {
		crate::api::subsonic::middleware::invalidate_subsonic_user_cache(username);
		manager.invalidate_subsonic_user(username).await;
	}
	HttpResponse::Ok().json(serde_json::json!({ "success": success }))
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
