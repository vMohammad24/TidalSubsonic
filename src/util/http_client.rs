use crate::api::subsonic::models::SubsonicResponseWrapper;
use crate::api::subsonic::response::SubsonicResponder;
use actix_web::{
	FromRequest, HttpMessage, HttpRequest, Responder, dev::Payload, error::InternalError,
};
use serde::Deserializer;
use serde::de::{self, DeserializeOwned, Visitor};
use std::borrow::Cow;
use std::fmt;
use std::future::{Ready, ready};
use std::ops::Deref;

pub use tss_tidal::http_client::http_client;

#[derive(Clone, Debug)]
pub struct MergedQueryString(pub String);

pub fn with_merged_query_string<R>(req: &HttpRequest, f: impl FnOnce(&str) -> R) -> R {
	let extensions = req.extensions();
	if let Some(merged) = extensions.get::<MergedQueryString>() {
		f(merged.0.as_str())
	} else {
		drop(extensions);
		f(req.query_string())
	}
}

pub fn deserialize_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
	D: Deserializer<'de>,
{
	struct ListVisitor;

	impl<'de> Visitor<'de> for ListVisitor {
		type Value = Option<Vec<String>>;

		fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
			formatter.write_str("a string or a sequence of strings")
		}

		fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
		where
			E: de::Error,
		{
			if !v.contains(',') {
				let trimmed = v.trim();
				return Ok((!trimmed.is_empty()).then(|| vec![trimmed.to_owned()]));
			}

			let res: Vec<String> = v
				.split(',')
				.map(str::trim)
				.filter(|s| !s.is_empty())
				.map(String::from)
				.collect();

			Ok(if res.is_empty() { None } else { Some(res) })
		}

		fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
		where
			A: de::SeqAccess<'de>,
		{
			let mut res = Vec::with_capacity(seq.size_hint().unwrap_or(0));

			while let Some(value) = seq.next_element::<Cow<'de, str>>()? {
				if !value.contains(',') {
					let trimmed = value.trim();
					if !trimmed.is_empty() {
						if trimmed.len() == value.len() {
							res.push(value.into_owned());
						} else {
							res.push(trimmed.to_owned());
						}
					}
					continue;
				}
				res.extend(
					value
						.split(',')
						.map(str::trim)
						.filter(|s| !s.is_empty())
						.map(String::from),
				);
			}

			Ok(if res.is_empty() { None } else { Some(res) })
		}

		fn visit_none<E>(self) -> Result<Self::Value, E>
		where
			E: de::Error,
		{
			Ok(None)
		}

		fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
		where
			D: Deserializer<'de>,
		{
			deserializer.deserialize_any(self)
		}
	}

	deserializer.deserialize_any(ListVisitor)
}

pub struct QsQuery<T>(pub T);

impl<T> QsQuery<T> {
	pub fn into_inner(self) -> T {
		self.0
	}
}

impl<T> Deref for QsQuery<T> {
	type Target = T;

	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

impl<T> FromRequest for QsQuery<T>
where
	T: DeserializeOwned,
{
	type Error = actix_web::Error;
	type Future = Ready<Result<Self, Self::Error>>;

	fn from_request(req: &HttpRequest, _payload: &mut Payload) -> Self::Future {
		let parsed = with_merged_query_string(req, |query| serde_qs::from_str::<T>(query));
		ready(parsed.map(QsQuery).map_err(|_| {
			const MESSAGE: &str = "Missing or invalid request parameters";
			let response =
				SubsonicResponder(SubsonicResponseWrapper::error(10, MESSAGE)).respond_to(req);
			InternalError::from_response(MESSAGE, response).into()
		}))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::test as actix_test;
	use serde::Deserialize;

	#[derive(Debug, Deserialize, PartialEq, Eq)]
	struct SampleQuery {
		id: String,
		size: Option<u32>,
	}

	#[test]
	fn merged_query_string_prefers_extension_over_url_query() {
		let req = actix_test::TestRequest::get()
			.uri("/rest/test?id=from_url")
			.to_http_request();
		assert_eq!(with_merged_query_string(&req, str::to_owned), "id=from_url");

		req.extensions_mut()
			.insert(MergedQueryString("id=from_body&size=300".to_string()));
		assert_eq!(
			with_merged_query_string(&req, str::to_owned),
			"id=from_body&size=300"
		);
	}

	#[actix_web::test]
	async fn query_errors_use_the_requested_subsonic_format() {
		use crate::api::subsonic::middleware::SubsonicAuth;
		use actix_web::{App, HttpResponse, http::header, web};

		let app = actix_test::init_service(App::new().wrap(SubsonicAuth).route(
			"/rest/getCoverArt",
			web::to(|_: QsQuery<SampleQuery>| async { HttpResponse::NoContent().finish() }),
		))
		.await;

		let missing = actix_test::TestRequest::get()
			.uri("/rest/getCoverArt")
			.to_request();
		let response = actix_test::call_service(&app, missing).await;
		assert_eq!(response.status(), 200);
		let body = actix_test::read_body(response).await;
		let xml = std::str::from_utf8(&body).expect("error XML");
		assert!(xml.contains(r#"status="failed""#));
		assert!(xml.contains(r#"<error code="10""#));

		let malformed = actix_test::TestRequest::post()
			.uri("/rest/getCoverArt?id=1")
			.insert_header((header::CONTENT_TYPE, "application/x-www-form-urlencoded"))
			.set_payload("f=json&size=invalid-secret-value")
			.to_request();
		let response = actix_test::call_service(&app, malformed).await;
		assert_eq!(response.status(), 200);
		let body: serde_json::Value = actix_test::read_body_json(response).await;
		let error = &body["subsonic-response"];
		assert_eq!(error["status"], "failed");
		assert_eq!(error["openSubsonic"], true);
		assert_eq!(error["error"]["code"], 10);
		assert_eq!(
			error["error"]["message"],
			"Missing or invalid request parameters"
		);

		let jsonp = actix_test::TestRequest::get()
			.uri("/rest/getCoverArt?f=jsonp&callback=showError")
			.to_request();
		let body = actix_test::call_and_read_body(&app, jsonp).await;
		assert!(body.starts_with(b"showError("));
		assert!(body.ends_with(b");"));
	}

	#[actix_web::test]
	async fn qs_query_deserializes_from_merged_query_string() {
		let req = actix_test::TestRequest::post()
			.uri("/rest/test?size=640")
			.to_http_request();
		req.extensions_mut()
			.insert(MergedQueryString("size=640&id=track-42".to_string()));

		let mut payload = Payload::None;
		let extracted = QsQuery::<SampleQuery>::from_request(&req, &mut payload)
			.await
			.expect("should deserialize merged query string");
		assert_eq!(
			extracted.into_inner(),
			SampleQuery {
				id: "track-42".to_string(),
				size: Some(640),
			}
		);
	}

	#[derive(Debug, Deserialize, PartialEq, Eq)]
	struct ListQuery {
		#[serde(default, deserialize_with = "deserialize_list")]
		id: Option<Vec<String>>,
	}

	#[test]
	fn deserialize_list_handles_single_csv_and_repeated_values() {
		let single: ListQuery = serde_qs::from_str("id=123").expect("single");
		assert_eq!(single.id, Some(vec!["123".to_string()]));

		let csv: ListQuery = serde_qs::from_str("id=1,2%20,%203,").expect("csv");
		assert_eq!(
			csv.id,
			Some(vec!["1".to_string(), "2".to_string(), "3".to_string()])
		);

		let repeated: ListQuery =
			serde_qs::from_str("id[0]=10&id[1]=20,30&id[2]=%20").expect("seq");
		assert_eq!(
			repeated.id,
			Some(vec!["10".to_string(), "20".to_string(), "30".to_string()])
		);

		let empty: ListQuery = serde_qs::from_str("id=%20,%20").expect("empty");
		assert_eq!(empty.id, None);
	}
}
