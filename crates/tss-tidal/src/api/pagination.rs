use super::{TidalApi, openapi::Document};
use crate::config::OPENAPI_V2_URL;
use crate::error::TidalError;
use crate::models::PlaylistLinks;
use crate::session::ApiVersion;
use reqwest::{Method, Url};
use serde::{Deserialize, de::DeserializeOwned};
use std::borrow::Cow;
use std::collections::HashSet;

const MAX_PAGES: usize = 12_800;

#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "PlaylistLinks")]
pub(super) struct Continuation(Option<String>);

impl TryFrom<PlaylistLinks> for Continuation {
	type Error = TidalError;

	fn try_from(links: PlaylistLinks) -> Result<Self, Self::Error> {
		links.cursor().map(Self)
	}
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Meta {
	#[serde(alias = "totalNumberOfItems", alias = "totalCount")]
	pub total: Option<i32>,
}

fn cursor_from_next(next: &str) -> Result<String, TidalError> {
	Url::parse(OPENAPI_V2_URL)
		.and_then(|base| base.join(next))
		.ok()
		.and_then(|url| {
			url.query_pairs()
				.find(|(key, value)| key == "page[cursor]" && !value.is_empty())
				.map(|(_, value)| value.into_owned())
		})
		.ok_or_else(|| TidalError::Unexpected("Missing Tidal page cursor".into()))
}

impl PlaylistLinks {
	pub(super) fn cursor(self) -> Result<Option<String>, TidalError> {
		if let Some(cursor) = self
			.meta
			.and_then(|m| m.next_cursor)
			.filter(|s| !s.is_empty())
		{
			return Ok(Some(cursor));
		}
		let Some(next) = self.next.filter(|link| !link.is_empty()) else {
			return Ok(None);
		};
		cursor_from_next(&next).map(Some)
	}
}

#[derive(Default)]
pub(super) struct Pager<'a> {
	current: Option<Cow<'a, str>>,
	previous: HashSet<Cow<'a, str>>,
}

impl<'a> Pager<'a> {
	pub(super) fn from_cached(next: &'a Continuation) -> Self {
		Self {
			current: next.0.as_deref().map(Cow::Borrowed),
			previous: HashSet::new(),
		}
	}

	pub(super) fn cursor(&self) -> Option<&str> {
		self.current.as_deref()
	}

	pub(super) fn advance(&mut self, links: Continuation) -> Result<bool, TidalError> {
		let next = self.checked_next(links)?;
		Ok(self.set_next(next))
	}

	pub(super) fn checked_next(&self, links: Continuation) -> Result<Option<String>, TidalError> {
		let Some(next) = links.0 else {
			return Ok(None);
		};
		if self.cursor() == Some(next.as_str()) || self.previous.contains(next.as_str()) {
			return Err(TidalError::Unexpected("Repeated Tidal page cursor".into()));
		}
		if self.previous.len() >= MAX_PAGES - 2 {
			return Err(TidalError::Unexpected("Too many Tidal pages".into()));
		}
		Ok(Some(next))
	}

	pub(super) fn set_next(&mut self, next: Option<String>) -> bool {
		let Some(next) = next else {
			return false;
		};
		if let Some(previous) = self.current.replace(Cow::Owned(next)) {
			self.previous.insert(previous);
		}
		true
	}
}

pub(super) async fn page<T: DeserializeOwned>(
	api: &TidalApi,
	path: &str,
	params: &[(&str, &str)],
	cursor: Option<&str>,
) -> Result<Document<T>, TidalError> {
	request(api, path, params, cursor).await
}

pub(super) async fn request<T: DeserializeOwned>(
	api: &TidalApi,
	path: &str,
	params: &[(&str, &str)],
	cursor: Option<&str>,
) -> Result<T, TidalError> {
	let mut continuation;
	let query = if let Some(token) = cursor {
		continuation = Vec::with_capacity(params.len() + 1);
		continuation.extend_from_slice(params);
		continuation.push(("page[cursor]", token));
		&continuation
	} else {
		params
	};
	api.session
		.request(Method::GET, path, Some(query), None, ApiVersion::OpenApi)
		.await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cursors_preserve_opaque_values_and_reject_cycles() -> Result<(), TidalError> {
		let first: Continuation = serde_json::from_str(
			r#"{"meta":{"nextCursor":"a+b/c="},"next":"?page[cursor]=other"}"#,
		)?;
		let second: Continuation = serde_json::from_str(
			r#"{"next":"/albums?page%5Bcursor%5D=two%2B%3D&countryCode=FR"}"#,
		)?;
		let mut pager = Pager::from_cached(&first);
		assert_eq!(pager.cursor(), Some("a+b/c="));
		assert!(pager.advance(second)?);
		assert_eq!(pager.cursor(), Some("two+="));
		assert!(pager.advance(Continuation(Some("a+b/c=".into()))).is_err());
		assert!(!pager.advance(Continuation::default())?);
		assert!(cursor_from_next("/albums?unrelated=1").is_err());
		Ok(())
	}
}
