use actix_web::body::BoxBody;
use actix_web::http::header::ContentType;
use actix_web::{HttpMessage, HttpRequest, HttpResponse, Responder};
use quick_xml::se::to_string;

use crate::api::error::AppError;
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::SubsonicResponseWrapper;
use crate::util::http_client::merged_query_string;

const DEFAULT_JSONP_CALLBACK: &str = "subsonicCallback";
const MAX_JSONP_CALLBACK_LEN: usize = 128;

pub struct SubsonicResponder(pub SubsonicResponseWrapper);

pub struct ApiResult(pub Result<SubsonicResponseWrapper, AppError>);

impl ApiResult {
	pub fn from_result<E: Into<AppError>>(res: Result<SubsonicResponseWrapper, E>) -> Self {
		ApiResult(res.map_err(Into::into))
	}
}

impl<E: Into<AppError>> From<Result<SubsonicResponseWrapper, E>> for ApiResult {
	fn from(res: Result<SubsonicResponseWrapper, E>) -> Self {
		ApiResult(res.map_err(Into::into))
	}
}

impl Responder for ApiResult {
	type Body = BoxBody;

	fn respond_to(self, req: &HttpRequest) -> HttpResponse<Self::Body> {
		match self.0 {
			Ok(wrapper) => SubsonicResponder(wrapper).respond_to(req),
			Err(err) => {
				let (code, msg) = err.into_subsonic_code_and_msg();
				let error_wrapper = SubsonicResponseWrapper::error(code, &msg);
				SubsonicResponder(error_wrapper).respond_to(req)
			}
		}
	}
}

fn decode_query_component(raw: &str) -> String {
	let replaced = raw.replace('+', " ");
	urlencoding::decode(&replaced)
		.map(std::borrow::Cow::into_owned)
		.unwrap_or(replaced)
}

fn extract_query_values(query: &str, name: &str) -> Vec<String> {
	let mut values = Vec::new();
	for pair in query.split('&') {
		if pair.is_empty() {
			continue;
		}
		let (raw_key, raw_val) = match pair.split_once('=') {
			Some((k, v)) => (k, v),
			None => (pair, ""),
		};
		if decode_query_component(raw_key) == name {
			values.push(decode_query_component(raw_val));
		}
	}
	values
}

fn normalize_format(raw: Option<&str>) -> &'static str {
	match raw {
		Some(fmt) if fmt.eq_ignore_ascii_case("json") => "json",
		Some(fmt) if fmt.eq_ignore_ascii_case("jsonp") => "jsonp",
		_ => "xml",
	}
}

pub(super) fn is_valid_jsonp_callback(cb: &str) -> bool {
	if cb.is_empty() || cb.len() > MAX_JSONP_CALLBACK_LEN {
		return false;
	}
	cb.split('.').all(|segment| {
		let mut chars = segment.chars();
		let Some(first) = chars.next() else {
			return false;
		};
		(first.is_ascii_alphabetic() || first == '_' || first == '$')
			&& chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
	})
}

pub(super) fn strip_at_prefix(val: &mut serde_json::Value) {
	match val {
		serde_json::Value::Object(map) => {
			if map.keys().any(|k| k.starts_with('@') || k == "$text") {
				let old_map = std::mem::take(map);
				for (mut k, mut v) in old_map {
					strip_at_prefix(&mut v);
					if k == "$text" {
						k = "value".to_string();
					} else if k.starts_with('@') {
						k.remove(0);
					}
					map.insert(k, v);
				}
			} else {
				for v in map.values_mut() {
					strip_at_prefix(v);
				}
			}
		}
		serde_json::Value::Array(arr) => {
			for v in arr {
				strip_at_prefix(v);
			}
		}
		_ => {}
	}
}

impl Responder for SubsonicResponder {
	type Body = BoxBody;

	fn respond_to(self, req: &HttpRequest) -> HttpResponse<Self::Body> {
		let query = merged_query_string(req);
		let format: &str = {
			let extensions = req.extensions();
			if let Some(ctx) = extensions.get::<SubsonicContext>() {
				normalize_format(Some(ctx.format.as_str()))
			} else {
				let format_values = extract_query_values(query.as_ref(), "f");
				normalize_format(format_values.last().map(String::as_str))
			}
		};

		if format == "xml" {
			return match to_string(&self.0.response) {
				Ok(xml_str) => HttpResponse::Ok()
					.content_type(ContentType::xml())
					.body(format!(
						"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{}",
						xml_str
					)),
				Err(e) => HttpResponse::InternalServerError()
					.content_type(ContentType::plaintext())
					.body(format!("XML Serialization Error: {}", e)),
			};
		}

		let mut val = match serde_json::to_value(&self.0) {
			Ok(v) => v,
			Err(e) => {
				return HttpResponse::InternalServerError()
					.content_type(ContentType::plaintext())
					.body(format!("JSON Serialization Error: {}", e));
			}
		};

		strip_at_prefix(&mut val);

		let json_str = match serde_json::to_string(&val) {
			Ok(s) => s,
			Err(e) => {
				return HttpResponse::InternalServerError()
					.content_type(ContentType::plaintext())
					.body(format!("JSON Stringify Error: {}", e));
			}
		};

		if format == "jsonp" {
			let callbacks = extract_query_values(query.as_ref(), "callback");
			if callbacks.iter().any(|cb| !is_valid_jsonp_callback(cb)) {
				return HttpResponse::BadRequest()
					.content_type(ContentType::plaintext())
					.body("Invalid JSONP callback parameter");
			}
			let callback = callbacks
				.last()
				.map(String::as_str)
				.unwrap_or(DEFAULT_JSONP_CALLBACK);

			HttpResponse::Ok()
				.content_type("application/javascript")
				.insert_header(("X-Content-Type-Options", "nosniff"))
				.body(format!("{}({});", callback, json_str))
		} else {
			HttpResponse::Ok()
				.content_type(ContentType::json())
				.body(json_str)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::body::to_bytes;
	use actix_web::test;

	#[actix_web::test]
	async fn test_strip_at_prefix_nested() {
		let mut json_val = serde_json::json!({
			"@status": "ok",
			"@version": "1.16.1",
			"nested": {
				"@id": "123",
				"name": "test",
				"items": [
					{ "@item_id": "456" }
				]
			}
		});

		strip_at_prefix(&mut json_val);

		let expected = serde_json::json!({
			"status": "ok",
			"version": "1.16.1",
			"nested": {
				"id": "123",
				"name": "test",
				"items": [
					{ "item_id": "456" }
				]
			}
		});

		assert_eq!(json_val, expected);
	}

	#[actix_web::test]
	async fn test_subsonic_responder_xml_output() {
		let wrapper = SubsonicResponseWrapper::ok();
		let req = test::TestRequest::get()
			.uri("/rest/ping?f=xml")
			.to_http_request();

		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
		assert!(body_str.contains("<subsonic-response"));
		assert!(body_str.contains("status=\"ok\""));
	}

	#[actix_web::test]
	async fn test_subsonic_responder_json_output() {
		let wrapper = SubsonicResponseWrapper::ok();
		let req = test::TestRequest::get()
			.uri("/rest/ping?f=json")
			.to_http_request();

		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.contains("\"subsonic-response\""));
		assert!(body_str.contains("\"status\":\"ok\""));
		// verify @ was stripped
		assert!(!body_str.contains("\"@status\""));
	}

	#[actix_web::test]
	async fn test_subsonic_responder_jsonp_output() {
		let wrapper = SubsonicResponseWrapper::ok();
		let req = test::TestRequest::get()
			.uri("/rest/ping?f=jsonp&callback=myCallback")
			.to_http_request();

		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
		assert_eq!(
			resp.headers()
				.get("X-Content-Type-Options")
				.and_then(|v| v.to_str().ok()),
			Some("nosniff")
		);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.starts_with("myCallback("));
		assert!(body_str.ends_with(");"));
		assert!(body_str.contains("\"subsonic-response\""));
	}

	#[actix_web::test]
	async fn test_subsonic_responder_jsonp_callback_validation() {
		use crate::util::http_client::MergedQueryString;

		for valid in ["cb", "_cb_1", "$jq.cb.fn", &"a".repeat(128)] {
			assert!(is_valid_jsonp_callback(valid), "expected valid: {valid}");
			let req = test::TestRequest::get()
				.uri(&format!("/rest/ping?f=jsonp&callback={valid}"))
				.to_http_request();
			let resp = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req);
			assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
			assert_eq!(
				resp.headers()
					.get("X-Content-Type-Options")
					.and_then(|v| v.to_str().ok()),
				Some("nosniff")
			);
		}

		// Default callback when omitted
		let req_default = test::TestRequest::get()
			.uri("/rest/ping?f=jsonp")
			.to_http_request();
		let resp_default =
			SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req_default);
		assert_eq!(resp_default.status(), actix_web::http::StatusCode::OK);
		let body_default = to_bytes(resp_default.into_body()).await.unwrap();
		assert!(String::from_utf8_lossy(&body_default).starts_with("subsonicCallback("));

		// MergedQueryString fallback for POST formPost
		let req_merged = test::TestRequest::post()
			.uri("/rest/ping")
			.to_http_request();
		req_merged
			.extensions_mut()
			.insert(MergedQueryString("f=jsonp&callback=app.cb_2".to_string()));
		let resp_merged = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req_merged);
		assert_eq!(resp_merged.status(), actix_web::http::StatusCode::OK);
		let body_merged = to_bytes(resp_merged.into_body()).await.unwrap();
		assert!(String::from_utf8_lossy(&body_merged).starts_with("app.cb_2("));

		let too_long = "a".repeat(129);
		let invalid_cases = [
			"",
			"1startsWithDigit",
			".startsWithDot",
			"endsWithDot.",
			"double..dot",
			"foo.1bar",
			"alert(1)",
			"foo;bar",
			"foo%3Cscript%3E",
			"cb%20with%20space",
			"cb+with+plus",
			too_long.as_str(),
		];
		for invalid in invalid_cases {
			let req = test::TestRequest::get()
				.uri(&format!("/rest/ping?f=jsonp&callback={invalid}"))
				.to_http_request();
			let resp = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req);
			assert_eq!(
				resp.status(),
				actix_web::http::StatusCode::BAD_REQUEST,
				"expected 400 for callback: {invalid}"
			);
		}

		// Parameter pollution: valid + invalid callback must be rejected
		let req_hpp = test::TestRequest::get()
			.uri("/rest/ping?f=jsonp&callback=validCb&callback=alert(1)")
			.to_http_request();
		let resp_hpp = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req_hpp);
		assert_eq!(resp_hpp.status(), actix_web::http::StatusCode::BAD_REQUEST);
	}

	#[actix_web::test]
	async fn test_subsonic_lyrics_xml_and_json_serialization() {
		use crate::api::subsonic::models::SubsonicLyrics;

		let lyrics = SubsonicLyrics {
			artist: Some("Daft Punk".to_string()),
			title: Some("Get Lucky".to_string()),
			value: "Like the legend of the phoenix".to_string(),
		};

		let xml_req = test::TestRequest::get()
			.uri("/rest/getLyrics?f=xml")
			.to_http_request();
		let xml_resp = SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(lyrics.clone()))
			.respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);
		let xml_body =
			String::from_utf8_lossy(&to_bytes(xml_resp.into_body()).await.unwrap()).into_owned();
		assert!(xml_body.contains(
			"<lyrics artist=\"Daft Punk\" title=\"Get Lucky\">Like the legend of the phoenix</lyrics>"
		));
		assert!(!xml_body.contains("value="));

		let json_req = test::TestRequest::get()
			.uri("/rest/getLyrics?f=json")
			.to_http_request();
		let json_resp = SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(lyrics))
			.respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);
		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap();
		let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
		assert_eq!(
			parsed["subsonic-response"]["lyrics"],
			serde_json::json!({
				"artist": "Daft Punk",
				"title": "Get Lucky",
				"value": "Like the legend of the phoenix"
			})
		);

		// Verify $text -> value mapping even when no @-prefixed attributes are present
		let bare_lyrics = SubsonicLyrics {
			artist: None,
			title: None,
			value: "Plain lyrics text".to_string(),
		};
		let bare_json_resp =
			SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(bare_lyrics))
				.respond_to(&json_req);
		let bare_json_bytes = to_bytes(bare_json_resp.into_body()).await.unwrap();
		let bare_parsed: serde_json::Value = serde_json::from_slice(&bare_json_bytes).unwrap();
		assert_eq!(
			bare_parsed["subsonic-response"]["lyrics"],
			serde_json::json!({ "value": "Plain lyrics text" })
		);
	}

	#[actix_web::test]
	async fn test_subsonic_lyrics_list_xml_and_json_serialization() {
		use crate::api::subsonic::models::{LyricsLine, LyricsList, StructuredLyrics};

		let lyrics_list = LyricsList {
			structured_lyrics: vec![StructuredLyrics {
				display_artist: Some("Daft Punk".to_string()),
				display_title: Some("Get Lucky".to_string()),
				lang: "eng".to_string(),
				synced: true,
				line: vec![
					LyricsLine {
						start: Some(1500),
						value: "Like the legend of the phoenix".to_string(),
					},
					LyricsLine {
						start: None,
						value: "Unsynced line".to_string(),
					},
				],
			}],
		};

		let xml_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?f=xml")
			.to_http_request();
		let xml_resp =
			SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics_list(lyrics_list.clone()))
				.respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);
		let xml_body =
			String::from_utf8_lossy(&to_bytes(xml_resp.into_body()).await.unwrap()).into_owned();
		assert!(xml_body.contains(
			"<lyricsList><structuredLyrics displayArtist=\"Daft Punk\" displayTitle=\"Get Lucky\" lang=\"eng\" synced=\"true\"><line start=\"1500\">Like the legend of the phoenix</line><line>Unsynced line</line></structuredLyrics></lyricsList>"
		));

		let json_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?f=json")
			.to_http_request();
		let json_resp =
			SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics_list(lyrics_list))
				.respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);
		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap();
		let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
		assert_eq!(
			parsed["subsonic-response"]["lyricsList"],
			serde_json::json!({
				"structuredLyrics": [
					{
						"displayArtist": "Daft Punk",
						"displayTitle": "Get Lucky",
						"lang": "eng",
						"synced": true,
						"line": [
							{ "start": 1500, "value": "Like the legend of the phoenix" },
							{ "value": "Unsynced line" }
						]
					}
				]
			})
		);
	}

	#[actix_web::test]
	async fn test_subsonic_error_response_wrapper() {
		let err_wrapper = SubsonicResponseWrapper::error(70, "Resource not found");
		assert_eq!(err_wrapper.response.status, "failed");
		assert!(err_wrapper.response.error.is_some());

		let err = err_wrapper.response.error.unwrap();
		assert_eq!(err.code, 70);
		assert_eq!(err.message, "Resource not found");
	}

	#[actix_web::test]
	async fn test_subsonic_indexes_and_search_xml_attribute_serialization() {
		use crate::api::subsonic::models::{Index, Indexes, SearchResult3};

		let mut wrapper = SubsonicResponseWrapper::ok();
		wrapper.response.indexes = Some(Indexes {
			last_modified: 1600000000000,
			ignored_articles: Some("The A An".to_string()),
			index: vec![Index {
				name: "D".to_string(),
				artist: vec![],
			}],
		});
		wrapper.response.search_result3 = Some(SearchResult3 {
			artist: None,
			album: None,
			song: None,
		});

		let req = test::TestRequest::get()
			.uri("/rest/getIndexes?f=xml")
			.to_http_request();
		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.contains("<indexes lastModified=\"1600000000000\""));
		assert!(body_str.contains("<searchResult3"));
	}
}
