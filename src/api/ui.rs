use actix_session::Session;
use actix_web::http::header;
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use askama::Template;
use serde::Deserialize;

use crate::api::users::{check_create_user_rate_limit, validate_new_user_credentials};
use crate::tidal::manager::TidalClientManager;
use crate::util::crypto;
use crate::util::session::{
	StatusMessage, UserInfo, extract_user_id, extract_web_session, get_flash, get_users_info,
	set_flash,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HomeNotice {
	LoggedOut,
	AccountDeleted,
}

impl HomeNotice {
	pub(crate) fn from_code(code: &str) -> Option<Self> {
		match code {
			"logged_out" => Some(Self::LoggedOut),
			"account_deleted" => Some(Self::AccountDeleted),
			_ => None,
		}
	}

	pub(crate) fn message(self) -> &'static str {
		match self {
			Self::LoggedOut => "You have been logged out successfully.",
			Self::AccountDeleted => "Your account has been deleted successfully.",
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HomeError {
	DataRequestCooldown,
}

impl HomeError {
	pub(crate) fn from_code(code: &str) -> Option<Self> {
		match code {
			"data_request_cooldown" => Some(Self::DataRequestCooldown),
			_ => None,
		}
	}

	pub(crate) fn message(self) -> &'static str {
		match self {
			Self::DataRequestCooldown => {
				"You have already requested your data recently. You can request it again after the 30-day cooldown."
			}
		}
	}
}

#[derive(Deserialize, Default)]
pub struct HomeQuery {
	pub logged_out: Option<String>,
	pub account_deleted: Option<String>,
	pub notice: Option<String>,
	pub error: Option<String>,
}

fn resolve_home_status(query: &HomeQuery, flash: Option<StatusMessage>) -> Option<StatusMessage> {
	if let Some(msg) = flash {
		return Some(msg);
	}
	if let Some(err) = query.error.as_deref().and_then(HomeError::from_code) {
		return Some(StatusMessage::Error(err.message().to_string()));
	}
	if let Some(notice) = query.notice.as_deref().and_then(HomeNotice::from_code) {
		return Some(StatusMessage::Success(notice.message().to_string()));
	}
	if query.logged_out.is_some() {
		return Some(StatusMessage::Success(
			HomeNotice::LoggedOut.message().to_string(),
		));
	}
	if query.account_deleted.is_some() {
		return Some(StatusMessage::Success(
			HomeNotice::AccountDeleted.message().to_string(),
		));
	}
	None
}

#[derive(Deserialize)]
struct CreateUserForm {
	username: String,
	password: String,
}

#[derive(Deserialize)]
struct DeleteUserForm {
	username: String,
}

#[derive(Deserialize)]
struct UpdateFeaturesForm {
	username: String,
	#[serde(default)]
	use_playlists: Option<String>,
	#[serde(default)]
	use_favorites: Option<String>,
	#[serde(default)]
	use_event_batch: Option<String>,
}

#[derive(Template)]
#[template(path = "index.html")]
pub struct IndexTemplate {
	pub is_authenticated: bool,
	pub tidal_username: String,
	pub status_message: Option<StatusMessage>,
	pub server_url: String,
	pub users: Vec<UserInfo>,
}

#[derive(Template)]
#[template(path = "users_list.html")]
pub struct UsersListTemplate {
	pub users: Vec<UserInfo>,
}

fn write_escaped_html(out: &mut String, input: &str) {
	out.reserve(input.len());
	let mut last = 0;
	for (idx, ch) in input.char_indices() {
		let escaped = match ch {
			'&' => "&amp;",
			'<' => "&lt;",
			'>' => "&gt;",
			'"' => "&quot;",
			'\'' => "&#39;",
			_ => continue,
		};
		out.push_str(&input[last..idx]);
		out.push_str(escaped);
		last = idx + ch.len_utf8();
	}
	out.push_str(&input[last..]);
}

pub(crate) async fn render_user_update(
	req: &HttpRequest,
	session: &Session,
	manager: &TidalClientManager,
	tidal_user_id: &str,
	status: Option<StatusMessage>,
) -> HttpResponse {
	let status_code = match status {
		Some(StatusMessage::Error(_)) => actix_web::http::StatusCode::UNPROCESSABLE_ENTITY,
		_ => actix_web::http::StatusCode::OK,
	};

	if req.headers().contains_key("HX-Request") {
		let users = get_users_info(tidal_user_id, &manager.db).await;
		let template = UsersListTemplate { users };
		match template.render() {
			Ok(mut response_body) => {
				match status {
					Some(StatusMessage::Success(m)) => {
						response_body.push_str(
							r#"<div id="notification" hx-swap-oob="true" class="notification success">"#,
						);
						write_escaped_html(&mut response_body, &m);
						response_body.push_str("</div>");
					}
					Some(StatusMessage::Error(m)) => {
						response_body.push_str(
							r#"<div id="notification" hx-swap-oob="true" class="notification error">Error: "#,
						);
						write_escaped_html(&mut response_body, &m);
						response_body.push_str("</div>");
					}
					None => {
						response_body
							.push_str(r#"<div id="notification" hx-swap-oob="true"></div>"#);
					}
				}

				HttpResponse::build(status_code)
					.content_type("text/html")
					.body(response_body)
			}
			Err(e) => {
				tracing::error!(error = %e, "Template error");
				HttpResponse::InternalServerError().body("Internal Server Error")
			}
		}
	} else {
		if let Some(s) = status {
			match s {
				StatusMessage::Success(m) => set_flash(session, "success", &m),
				StatusMessage::Error(m) => set_flash(session, "error", &m),
			}
		}
		HttpResponse::SeeOther()
			.append_header(("Location", "/"))
			.finish()
	}
}

pub async fn home(
	query: web::Query<HomeQuery>,
	req: HttpRequest,
	session: Session,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let mut is_authenticated = false;
	let mut tidal_username = String::new();
	let mut tidal_user_id = None;

	if let Some((uid, username)) = extract_web_session(&req, &manager.db).await {
		is_authenticated = true;
		tidal_username = username;
		tidal_user_id = Some(uid);
	}

	let q = query.into_inner();
	let status_message = resolve_home_status(&q, get_flash(&session));

	let server_url = {
		let conn_info = req.connection_info();
		format!("{}://{}", conn_info.scheme(), conn_info.host())
	};

	let mut users = Vec::new();
	if let Some(ref uid) = tidal_user_id {
		users = get_users_info(uid, &manager.db).await;
	}

	let template = IndexTemplate {
		is_authenticated,
		tidal_username,
		status_message,
		server_url,
		users,
	};
	match template.render() {
		Ok(html) => HttpResponse::Ok()
			.content_type("text/html; charset=utf-8")
			.insert_header((header::CACHE_CONTROL, "no-store"))
			.body(html),
		Err(e) => {
			tracing::error!(error = %e, "Template error");
			HttpResponse::InternalServerError().body("Internal Server Error")
		}
	}
}

async fn create_user_form(
	form: web::Form<CreateUserForm>,
	req: HttpRequest,
	session: Session,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized().finish();
	};

	if !check_create_user_rate_limit(&tidal_user_id) {
		if req.headers().contains_key("HX-Request") {
			return HttpResponse::TooManyRequests()
				.content_type("text/html")
				.body(
					r#"<div id="notification" hx-swap-oob="true" class="notification error">Error: Too many requests. Please try again later.</div>"#,
				);
		}
		return HttpResponse::TooManyRequests().body("Too many requests. Please try again later.");
	}

	let status = match validate_new_user_credentials(&form.username, &form.password) {
		Err(msg) => Some(StatusMessage::Error(msg.into())),
		Ok(username) => match crypto::encrypt_string(&form.password) {
			Ok(encrypted_password) => {
				if manager
					.db
					.create_user(
						username,
						&tidal_user_id,
						Some(&encrypted_password),
						true,
						true,
						true,
					)
					.await
					.is_ok()
				{
					Some(StatusMessage::Success("User created successfully".into()))
				} else {
					Some(StatusMessage::Error("Username already exists".into()))
				}
			}
			Err(e) => {
				tracing::error!(error = %e, "Failed to encrypt user password");
				Some(StatusMessage::Error("Failed to create user".into()))
			}
		},
	};

	render_user_update(&req, &session, &manager, &tidal_user_id, status).await
}

async fn delete_user_form(
	form: web::Form<DeleteUserForm>,
	req: HttpRequest,
	session: Session,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized().finish();
	};

	let status = match manager
		.db
		.delete_user_for_owner(&form.username, &tidal_user_id)
		.await
	{
		Ok(true) => {
			crate::api::subsonic::middleware::invalidate_subsonic_user_cache(&form.username);
			manager.invalidate_subsonic_user(&form.username).await;
			Some(StatusMessage::Success("User deleted successfully".into()))
		}
		Ok(false) => Some(StatusMessage::Error("User not found".into())),
		Err(error) => {
			tracing::error!(%error, username = %form.username, "Failed to delete user");
			Some(StatusMessage::Error("Failed to delete user".into()))
		}
	};

	render_user_update(&req, &session, &manager, &tidal_user_id, status).await
}

async fn update_features_form(
	form: web::Form<UpdateFeaturesForm>,
	req: HttpRequest,
	session: Session,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized().finish();
	};

	let use_playlists = form.use_playlists.as_deref() == Some("true");
	let use_favorites = form.use_favorites.as_deref() == Some("true");
	let use_event_batch = form.use_event_batch.as_deref() == Some("true");

	let status = match manager
		.db
		.update_user_feature_flags_for_owner(
			&form.username,
			&tidal_user_id,
			Some(use_playlists),
			Some(use_favorites),
			Some(use_event_batch),
		)
		.await
	{
		Ok(true) => {
			crate::api::subsonic::middleware::invalidate_subsonic_user_cache(&form.username);
			Some(StatusMessage::Success(format!(
				"Features updated for \"{}\"",
				form.username
			)))
		}
		Ok(false) => Some(StatusMessage::Error("User not found".into())),
		Err(error) => {
			tracing::error!(%error, username = %form.username, "Failed to update features");
			Some(StatusMessage::Error("Failed to update features".into()))
		}
	};

	render_user_update(&req, &session, &manager, &tidal_user_id, status).await
}

pub fn config(cfg: &mut web::ServiceConfig) {
	cfg.service(web::resource("/").route(web::get().to(home)))
		.route("/users/create", web::post().to(create_user_form))
		.route("/users/delete", web::post().to(delete_user_form))
		.route("/users/features", web::post().to(update_features_form));
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn resolve_home_status_rejects_arbitrary_query_strings() {
		let injected_error = HomeQuery {
			error: Some("Click evil.example to reset your password".to_string()),
			..Default::default()
		};
		assert_eq!(resolve_home_status(&injected_error, None), None);

		let unknown_notice = HomeQuery {
			notice: Some("arbitrary_success_message".to_string()),
			..Default::default()
		};
		assert_eq!(resolve_home_status(&unknown_notice, None), None);

		// Verify arbitrary `?success=...` query parameters are ignored on deserialization.
		let parsed: HomeQuery =
			serde_qs::from_str("success=Spoofed+message&error=Spoofed+error").expect("parse");
		assert_eq!(resolve_home_status(&parsed, None), None);
	}

	#[test]
	fn resolve_home_status_maps_fixed_codes_and_prefers_flash() {
		let logged_out = HomeQuery {
			notice: Some("logged_out".to_string()),
			..Default::default()
		};
		assert_eq!(
			resolve_home_status(&logged_out, None),
			Some(StatusMessage::Success(
				HomeNotice::LoggedOut.message().to_string()
			))
		);

		let deleted = HomeQuery {
			notice: Some("account_deleted".to_string()),
			..Default::default()
		};
		assert_eq!(
			resolve_home_status(&deleted, None),
			Some(StatusMessage::Success(
				HomeNotice::AccountDeleted.message().to_string()
			))
		);

		let legacy_logged_out = HomeQuery {
			logged_out: Some("true".to_string()),
			..Default::default()
		};
		assert_eq!(
			resolve_home_status(&legacy_logged_out, None),
			Some(StatusMessage::Success(
				HomeNotice::LoggedOut.message().to_string()
			))
		);

		let cooldown = HomeQuery {
			error: Some("data_request_cooldown".to_string()),
			..Default::default()
		};
		assert_eq!(
			resolve_home_status(&cooldown, None),
			Some(StatusMessage::Error(
				HomeError::DataRequestCooldown.message().to_string()
			))
		);

		let flash = Some(StatusMessage::Error(
			"You requested your data on 01/12/2026. You can request it again in 15 days."
				.to_string(),
		));
		assert_eq!(resolve_home_status(&cooldown, flash.clone()), flash);
	}

	#[test]
	fn write_escaped_html_escapes_special_characters_single_pass() {
		let mut out = String::new();
		write_escaped_html(&mut out, r#"<script>"a" & 'b'</script>"#);
		assert_eq!(
			out,
			"&lt;script&gt;&quot;a&quot; &amp; &#39;b&#39;&lt;/script&gt;"
		);

		let mut clean = String::from("prefix:");
		write_escaped_html(&mut clean, "plain text 123");
		assert_eq!(clean, "prefix:plain text 123");
	}
}
