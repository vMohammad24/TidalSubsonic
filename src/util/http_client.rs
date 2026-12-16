use actix_web::{FromRequest, HttpMessage, HttpRequest, dev::Payload, error::ErrorBadRequest};
use serde::Deserializer;
use serde::de::{self, DeserializeOwned, Visitor};
use std::borrow::Cow;
use std::fmt;
use std::future::{Ready, ready};
use std::ops::Deref;

pub use tss_tidal::http_client::http_client;

#[derive(Clone, Debug)]
pub struct MergedQueryString(pub String);

pub fn merged_query_string(req: &HttpRequest) -> Cow<'_, str> {
	if let Some(merged) = req.extensions().get::<MergedQueryString>() {
		Cow::Owned(merged.0.clone())
	} else {
		Cow::Borrowed(req.query_string())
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

			while let Some(value) = seq.next_element::<String>()? {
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
		let query = merged_query_string(req);

		match serde_qs::from_str::<T>(query.as_ref()) {
			Ok(val) => ready(Ok(QsQuery(val))),
			Err(e) => {
				tracing::error!(error = %e, path = %req.path(), "Query deserialize error");
				ready(Err(ErrorBadRequest("Query deserialize error")))
			}
		}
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
		assert_eq!(merged_query_string(&req), "id=from_url");

		req.extensions_mut()
			.insert(MergedQueryString("id=from_body&size=300".to_string()));
		assert_eq!(merged_query_string(&req), "id=from_body&size=300");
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
}
