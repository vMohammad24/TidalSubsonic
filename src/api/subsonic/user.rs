use actix_web::{Responder, web};
use serde::Deserialize;

use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{SubsonicResponseWrapper, User};
use crate::api::subsonic::response::SubsonicResponder;
use crate::util::http_client::QsQuery;

pub async fn get_avatar() -> impl Responder {
	tracing::warn!("getAvatar called, but avatars are not supported.");
	SubsonicResponder(SubsonicResponseWrapper::error(70, "Avatars not supported"))
}

#[derive(Deserialize)]
pub struct GetUserQuery {
	pub username: Option<String>,
}

pub async fn get_user(
	query: QsQuery<GetUserQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	if let Some(requested) = query
		.username
		.as_deref()
		.map(str::trim)
		.filter(|name| !name.is_empty())
		&& requested != subsonic_ctx.user
	{
		return SubsonicResponder(SubsonicResponseWrapper::error(
			50,
			"User is not authorized for the given operation",
		));
	}

	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.user = Some(User {
		username: subsonic_ctx.user.clone(),
		admin_role: false,
		settings_role: false,
		download_role: true,
		upload_role: false,
		playlist_role: true,
		cover_art_role: true,
		comment_role: false,
		podcast_role: false,
		stream_role: true,
		jukebox_role: false,
		share_role: false,
		scrobbling_enabled: true,
	});
	SubsonicResponder(resp)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::api::subsonic::middleware::SubsonicContextInner;
	use crate::api::subsonic::visibility::VisibilityPolicy;
	use crate::tidal::api::TidalApi;
	use crate::tidal::session::{Session, SessionOptions};
	use crate::util::http_client::MergedQueryString;
	use actix_web::body::to_bytes;
	use actix_web::{FromRequest, HttpMessage, dev::Payload, test};
	use std::sync::Arc;

	fn test_context(username: &str, format: &'static str) -> SubsonicContext {
		let session = Arc::new(Session::new(SessionOptions::default(), None));
		SubsonicContext::new(SubsonicContextInner {
			user: username.to_string(),
			format,
			tidal_api: TidalApi::new(session, false),
			use_playlists: true,
			use_favorites: true,
			use_event_batch: false,
			visibility: VisibilityPolicy::default(),
		})
	}

	#[actix_web::test]
	async fn get_user_defaults_to_context_user_and_sets_accurate_roles() {
		let req = test::TestRequest::get()
			.uri("/rest/getUser?f=json")
			.to_http_request();
		req.extensions_mut().insert(test_context("alice", "json"));

		let mut payload = Payload::None;
		let query = QsQuery::<GetUserQuery>::from_request(&req, &mut payload)
			.await
			.expect("query extraction");
		let ctx = web::ReqData::<SubsonicContext>::from_request(&req, &mut payload)
			.await
			.expect("context extraction");

		let resp = get_user(query, ctx).await.respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body = to_bytes(resp.into_body()).await.unwrap_or_default();
		let parsed: serde_json::Value = serde_json::from_slice(&body).expect("valid json");
		let user = &parsed["subsonic-response"]["user"];
		assert_eq!(user["username"], "alice");
		assert_eq!(user["adminRole"], false);
		assert_eq!(user["settingsRole"], false);
		assert_eq!(user["downloadRole"], true);
		assert_eq!(user["uploadRole"], false);
		assert_eq!(user["playlistRole"], true);
		assert_eq!(user["coverArtRole"], true);
		assert_eq!(user["commentRole"], false);
		assert_eq!(user["podcastRole"], false);
		assert_eq!(user["streamRole"], true);
		assert_eq!(user["jukeboxRole"], false);
		assert_eq!(user["shareRole"], false);
		assert_eq!(user["scrobblingEnabled"], true);
	}

	#[actix_web::test]
	async fn get_user_accepts_own_username_and_rejects_other_users() {
		let req = test::TestRequest::post()
			.uri("/rest/getUser")
			.to_http_request();
		req.extensions_mut().insert(test_context("alice", "json"));
		req.extensions_mut()
			.insert(MergedQueryString("username=alice&f=json".to_string()));

		let mut payload = Payload::None;
		let query = QsQuery::<GetUserQuery>::from_request(&req, &mut payload)
			.await
			.expect("query extraction");
		let ctx = web::ReqData::<SubsonicContext>::from_request(&req, &mut payload)
			.await
			.expect("context extraction");

		let resp = get_user(query, ctx).await.respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body = to_bytes(resp.into_body()).await.unwrap_or_default();
		let parsed: serde_json::Value = serde_json::from_slice(&body).expect("valid json");
		assert_eq!(parsed["subsonic-response"]["user"]["username"], "alice");

		// Non-admin user requesting another user must fail with Subsonic error code 50.
		let other_req = test::TestRequest::post()
			.uri("/rest/getUser")
			.to_http_request();
		other_req
			.extensions_mut()
			.insert(test_context("alice", "json"));
		other_req
			.extensions_mut()
			.insert(MergedQueryString("username=bob&f=json".to_string()));

		let other_query = QsQuery::<GetUserQuery>::from_request(&other_req, &mut payload)
			.await
			.expect("other query extraction");
		let other_ctx = web::ReqData::<SubsonicContext>::from_request(&other_req, &mut payload)
			.await
			.expect("other context extraction");

		let other_resp = get_user(other_query, other_ctx)
			.await
			.respond_to(&other_req);
		assert_eq!(other_resp.status(), actix_web::http::StatusCode::OK);
		let other_body = to_bytes(other_resp.into_body()).await.unwrap_or_default();
		let other_parsed: serde_json::Value =
			serde_json::from_slice(&other_body).expect("valid json");
		assert_eq!(other_parsed["subsonic-response"]["status"], "failed");
		assert_eq!(other_parsed["subsonic-response"]["error"]["code"], 50);

		let xml_req = test::TestRequest::get()
			.uri("/rest/getUser?f=xml")
			.to_http_request();
		xml_req
			.extensions_mut()
			.insert(test_context("alice", "xml"));
		let mut xml_payload = Payload::None;
		let xml_query = QsQuery::<GetUserQuery>::from_request(&xml_req, &mut xml_payload)
			.await
			.expect("xml query extraction");
		let xml_ctx = web::ReqData::<SubsonicContext>::from_request(&xml_req, &mut xml_payload)
			.await
			.expect("xml context extraction");
		let xml_resp = get_user(xml_query, xml_ctx).await.respond_to(&xml_req);
		let xml_body = to_bytes(xml_resp.into_body()).await.unwrap_or_default();
		let xml_str = String::from_utf8_lossy(&xml_body);
		assert!(xml_str.contains("<user username=\"alice\""));
		assert!(xml_str.contains("adminRole=\"false\""));
		assert!(xml_str.contains("streamRole=\"true\""));
	}
}
