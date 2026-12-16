use crate::db::DbManager;
use crate::tidal::manager::TidalClientManager;
use actix_session::Session;
use actix_web::HttpRequest;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const WEB_SESSION_COOKIE: &str = "tidal_subsonic_wsid";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusMessage {
	Success(String),
	Error(String),
}

pub struct UserInfo {
	pub username: String,
	pub listenbrainz_username: Option<String>,
	pub use_playlists: bool,
	pub use_favorites: bool,
	pub use_event_batch: bool,
	pub scrobbles: i64,
}

pub fn generate_session_token() -> String {
	format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub fn hash_session_token(token: &str) -> String {
	hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn is_secure_request(req: &HttpRequest) -> bool {
	req.connection_info().scheme().eq_ignore_ascii_case("https")
}

pub fn set_flash(session: &Session, kind: &str, msg: &str) {
	let _ = session.insert("flash_kind", kind.to_string());
	let _ = session.insert("flash_msg", msg.to_string());
}

pub fn get_flash(session: &Session) -> Option<StatusMessage> {
	let kind: Option<String> = session.get("flash_kind").ok().flatten();
	let msg: Option<String> = session.get("flash_msg").ok().flatten();

	let (Some(k), Some(m)) = (kind, msg) else {
		return None;
	};

	let _ = session.remove("flash_kind");
	let _ = session.remove("flash_msg");
	if k == "success" {
		Some(StatusMessage::Success(m))
	} else {
		Some(StatusMessage::Error(m))
	}
}

pub async fn extract_web_session(req: &HttpRequest, db: &DbManager) -> Option<(String, String)> {
	let cookie = req.cookie(WEB_SESSION_COOKIE)?;
	let token_hash = hash_session_token(cookie.value());
	match db.get_web_session(&token_hash).await {
		Ok(session) => session,
		Err(error) => {
			tracing::error!(%error, "Failed to load web session");
			None
		}
	}
}

pub async fn extract_user_id(req: &HttpRequest, manager: &TidalClientManager) -> Option<String> {
	extract_web_session(req, &manager.db)
		.await
		.map(|(tidal_user_id, _username)| tidal_user_id)
}

pub async fn get_users_info(tidal_user_id: &str, db: &DbManager) -> Vec<UserInfo> {
	let rows = sqlx::query!(
		r#"
		SELECT
			u.username as "username!",
			u.use_playlists as "use_playlists!",
			u.use_favorites as "use_favorites!",
			u.use_event_batch as "use_event_batch!",
			l.listenbrainz_username,
			COALESCE(s.scrobble_count, 0) as "scrobbles!"
		FROM subsonic_users u
		LEFT JOIN user_listenbrainz_links l ON u.username = l.subsonic_username
		LEFT JOIN (
			SELECT username, COUNT(*) as scrobble_count
			FROM scrobbles
			WHERE submission = true
			GROUP BY username
		) s ON u.username = s.username
		WHERE u.tidal_user_id = $1
		"#,
		tidal_user_id
	)
	.fetch_all(&db.pool)
	.await
	.unwrap_or_default();

	rows.into_iter()
		.map(|r| UserInfo {
			username: r.username,
			listenbrainz_username: r.listenbrainz_username,
			use_playlists: r.use_playlists,
			use_favorites: r.use_favorites,
			use_event_batch: r.use_event_batch,
			scrobbles: r.scrobbles,
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_session::SessionExt;
	use actix_web::test as actix_test;

	#[actix_web::test]
	async fn test_flash_messages() {
		let req = actix_test::TestRequest::default().to_http_request();
		let session = req.get_session();

		set_flash(&session, "success", "Operation completed!");
		let flash = get_flash(&session);
		assert_eq!(
			flash,
			Some(StatusMessage::Success("Operation completed!".to_string()))
		);

		let flash_after = get_flash(&session);
		assert!(flash_after.is_none());

		set_flash(&session, "error", "Operation failed!");
		let flash_err = get_flash(&session);
		assert_eq!(
			flash_err,
			Some(StatusMessage::Error("Operation failed!".to_string()))
		);
	}

	#[test]
	fn test_generate_session_token_is_random_hex() {
		let first = generate_session_token();
		let second = generate_session_token();
		assert_eq!(first.len(), 64);
		assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
		assert_ne!(first, second);
	}

	#[test]
	fn test_hash_session_token_is_sha256_hex() {
		let raw = "example-session-token";
		let hashed = hash_session_token(raw);
		assert_eq!(hashed.len(), 64);
		assert_ne!(hashed, raw);
		assert_eq!(hashed, hash_session_token(raw));
		assert_eq!(
			hash_session_token("abc"),
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
		);
	}

	#[test]
	fn test_is_secure_request_detects_https_and_forwarded_proto() {
		let http_req = actix_test::TestRequest::get().uri("/").to_http_request();
		assert!(!is_secure_request(&http_req));

		let https_req = actix_test::TestRequest::get()
			.uri("/")
			.insert_header(("X-Forwarded-Proto", "https"))
			.to_http_request();
		assert!(is_secure_request(&https_req));
	}
}
