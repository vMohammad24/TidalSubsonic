use std::borrow::Cow;

use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{
	License, OpenSubsonicExtension, SubsonicResponseWrapper, TokenInfo,
};
use crate::api::subsonic::response::SubsonicResponder;
use actix_web::Responder;

pub async fn ping() -> impl Responder {
	SubsonicResponder(SubsonicResponseWrapper::ok())
}

pub async fn get_license() -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.license = Some(License { valid: true });
	SubsonicResponder(resp)
}

pub async fn token_info(ctx: actix_web::web::ReqData<SubsonicContext>) -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.token_info = Some(TokenInfo {
		username: ctx.user.clone(),
	});
	SubsonicResponder(resp)
}

const fn extension(name: &'static str) -> OpenSubsonicExtension {
	OpenSubsonicExtension {
		name: Cow::Borrowed(name),
		versions: Cow::Borrowed(&[1]),
	}
}

const EXTENSIONS: &[OpenSubsonicExtension] = &[
	extension("songLyrics"),
	extension("formPost"),
	extension("indexBasedQueue"),
	extension("topSongsByArtistId"),
	extension("playbackReport"),
];

pub async fn get_open_subsonic_extensions() -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.open_subsonic_extensions = Some(Cow::Borrowed(EXTENSIONS));
	SubsonicResponder(resp)
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::body::to_bytes;
	use actix_web::test;

	#[actix_web::test]
	async fn test_ping_endpoint_response() {
		let req = test::TestRequest::get().uri("/rest/ping").to_http_request();
		let resp = ping().await.respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap_or_default();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.contains("<subsonic-response"));
		assert!(body_str.contains("status=\"ok\""));
	}

	#[actix_web::test]
	async fn test_get_license_endpoint_xml_and_json_response() {
		let xml_req = test::TestRequest::get()
			.uri("/rest/getLicense?f=xml")
			.to_http_request();
		let xml_resp = get_license().await.respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);

		let xml_bytes = to_bytes(xml_resp.into_body()).await.unwrap_or_default();
		let xml_str = String::from_utf8_lossy(&xml_bytes);
		assert!(xml_str.contains("status=\"ok\""));
		assert!(xml_str.contains("<license valid=\"true\"/>"));

		let json_req = test::TestRequest::get()
			.uri("/rest/getLicense?f=json")
			.to_http_request();
		let json_resp = get_license().await.respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);

		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap_or_default();
		let parsed: serde_json::Value =
			serde_json::from_slice(&json_bytes).expect("valid JSON license response");
		assert_eq!(parsed["subsonic-response"]["status"], "ok");
		assert_eq!(parsed["subsonic-response"]["license"]["valid"], true);
	}

	#[actix_web::test]
	async fn test_get_open_subsonic_extensions_xml_and_json_response() {
		let xml_req = test::TestRequest::get()
			.uri("/rest/getOpenSubsonicExtensions?f=xml")
			.to_http_request();
		let xml_resp = get_open_subsonic_extensions().await.respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);

		let xml_bytes = to_bytes(xml_resp.into_body()).await.unwrap_or_default();
		let xml_str = String::from_utf8_lossy(&xml_bytes);
		assert!(xml_str.contains("status=\"ok\""));
		assert!(xml_str.contains(
			"<openSubsonicExtensions name=\"songLyrics\"><versions>1</versions></openSubsonicExtensions>"
		));
		assert!(xml_str.contains(
			"<openSubsonicExtensions name=\"formPost\"><versions>1</versions></openSubsonicExtensions>"
		));

		let json_req = test::TestRequest::get()
			.uri("/rest/getOpenSubsonicExtensions?f=json")
			.to_http_request();
		let json_resp = get_open_subsonic_extensions().await.respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);

		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap_or_default();
		let parsed: serde_json::Value =
			serde_json::from_slice(&json_bytes).expect("valid JSON extensions response");
		assert_eq!(parsed["subsonic-response"]["status"], "ok");
		assert_eq!(
			parsed["subsonic-response"]["openSubsonicExtensions"],
			serde_json::json!([
				{ "name": "songLyrics", "versions": [1] },
				{ "name": "formPost", "versions": [1] },
				{ "name": "indexBasedQueue", "versions": [1] },
				{ "name": "topSongsByArtistId", "versions": [1] },
				{ "name": "playbackReport", "versions": [1] }
			])
		);
	}
}
