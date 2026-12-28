use super::{ApiVersion, Session};
use crate::error::TidalError;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use reqwest::Method;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum PageKey<'a> {
	Catalog {
		version: &'static str,
		path: &'a str,
		query: &'a [(&'a str, &'a str)],
	},
	Playlist(Uuid),
	Mix(&'a str),
	NextGenre(u32),
}

impl<'a> PageKey<'a> {
	pub(crate) fn catalog(
		version: ApiVersion,
		path: &'a str,
		query: &'a [(&'a str, &'a str)],
	) -> Option<Self> {
		if query.iter().any(|&(k, v)| {
			if k == "filter" {
				return version != ApiVersion::V1 || v != "EPSANDSINGLES";
			}
			!matches!(
				k,
				"filter[id]"
					| "include" | "includeLinkage"
					| "collapseBy" | "page[cursor]"
					| "limit" | "offset"
			)
		}) {
			return None;
		}
		let mut segments = path.strip_prefix('/')?.splitn(3, '/');
		let kind = segments.next()?;
		let id = segments.next();
		let suffix = segments.next();
		let eligible = match (version, kind, suffix) {
			(ApiVersion::V1, "genres", None) => id.is_none(),
			(ApiVersion::V1, "genres", Some("tracks" | "albums")) => {
				id.is_some_and(|id| !id.is_empty())
					&& query
						.iter()
						.any(|&(key, value)| key == "limit" && value.parse::<u32>().is_ok())
			}
			(ApiVersion::OpenApi, "tracks", None) if id.is_none() => {
				query
					.iter()
					.any(|&(k, v)| k == "include" && v.contains("albums.coverArt"))
					&& query.iter().any(|&(k, _)| k == "filter[id]")
			}
			(ApiVersion::OpenApi, "artists", Some("relationships/tracks"))
			| (ApiVersion::OpenApi, "tracks", Some("relationships/similarTracks"))
			| (ApiVersion::OpenApi, "albums" | "artists" | "tracks", None)
			| (ApiVersion::V1, "artists", Some("toptracks" | "albums"))
			| (ApiVersion::V1, "tracks", None | Some("recommendations"))
			| (ApiVersion::V1, "albums", Some("tracks")) => {
				id.is_some_and(|s| s.parse::<i64>().is_ok_and(|id| id > 0))
			}
			_ => false,
		};
		eligible.then_some(Self::Catalog {
			version: version.as_label(),
			path,
			query,
		})
	}
}

pub trait CatalogPages: Send + Sync {
	fn load<'a>(
		&'a self,
		account: i64,
		country: &'a str,
		key: PageKey<'a>,
	) -> BoxFuture<'a, Option<Bytes>>;
	fn save<'a>(
		&'a self,
		account: i64,
		country: &'a str,
		key: PageKey<'a>,
		body: &'a [u8],
	) -> BoxFuture<'a, ()>;
}

pub(crate) struct PendingPage<'a> {
	store: &'a dyn CatalogPages,
	account: i64,
	country: Arc<str>,
	key: PageKey<'a>,
	body: Bytes,
}

impl PendingPage<'_> {
	pub(crate) async fn save(self) {
		self.store
			.save(self.account, &self.country, self.key, &self.body)
			.await;
	}
}

impl Session {
	pub(crate) async fn catalog_get<'a, T: DeserializeOwned>(
		&'a self,
		version: ApiVersion,
		path: &'a str,
		query: &'a [(&'a str, &'a str)],
	) -> Result<(T, Option<PendingPage<'a>>), TidalError> {
		let page = self.catalog_pages().and_then(|(store, account, country)| {
			let key = PageKey::catalog(version, path, query)?;
			Some((store, account, country, key))
		});
		if let Some((store, account, country, key)) = &page {
			let cached = store
				.load(*account, country, *key)
				.await
				.and_then(|body| serde_json::from_slice(&body).ok());
			self.observer.page_cache_access(cached.is_some());
			if let Some(value) = cached {
				return Ok((value, None));
			}
		}
		let (value, body, country) = self
			.request_observed::<T, ()>(
				Method::GET,
				path,
				(!query.is_empty()).then_some(query),
				None,
				None,
				version,
			)
			.await?;
		let pending = page.and_then(|(store, account, requested, key)| {
			(requested == country && !body.is_empty()).then_some(PendingPage {
				store,
				account,
				country,
				key,
				body,
			})
		});
		Ok((value, pending))
	}

	pub fn with_catalog_pages(mut self, pages: Arc<dyn CatalogPages>) -> Self {
		self.pages = Some(pages);
		self
	}

	pub(crate) fn catalog_pages(&self) -> Option<(&dyn CatalogPages, i64, Arc<str>)> {
		let store = self.pages.as_deref()?;
		let id = self.user_id.filter(|&id| id > 0)?;
		let snapshot = self.snapshot_request_context().ok()?;
		Some((store, id, snapshot.country_code))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn genre_count_requests_require_a_numeric_limit_and_a_category() {
		for kind in ["tracks", "albums"] {
			let path = format!("/genres/rock/{kind}");
			for limit in ["0", "20"] {
				let query = [("limit", limit), ("offset", "0")];
				assert!(PageKey::catalog(ApiVersion::V1, &path, &query).is_some());
				assert!(PageKey::catalog(ApiVersion::V1, "/genres//tracks", &query).is_none());
			}
			for limit in ["", "-1", "none"] {
				let query = [("limit", limit)];
				assert!(PageKey::catalog(ApiVersion::V1, &path, &query).is_none());
			}
		}
	}

	#[test]
	fn only_catalog_pages_can_be_replayed() {
		assert!(
			PageKey::catalog(
				ApiVersion::OpenApi,
				"/tracks/7",
				&[("shareCode", "private")]
			)
			.is_none()
		);
		for path in [
			"/artists/3/relationships/tracks",
			"/tracks/7/relationships/similarTracks",
			"/albums/5",
			"/tracks/22",
		] {
			assert!(PageKey::catalog(ApiVersion::OpenApi, path, &[]).is_some());
		}
		assert!(PageKey::catalog(ApiVersion::V1, "/albums/12/tracks", &[]).is_some());
		assert!(PageKey::catalog(ApiVersion::V1, "/artists/12/toptracks", &[]).is_some());
		assert!(PageKey::catalog(ApiVersion::V1, "/tracks/12/recommendations", &[]).is_some());
		assert!(
			PageKey::catalog(
				ApiVersion::V1,
				"/artists/12/albums",
				&[("filter", "EPSANDSINGLES")]
			)
			.is_some()
		);
		assert!(
			PageKey::catalog(ApiVersion::V1, "/artists/12/albums", &[("filter", "other")])
				.is_none()
		);
		assert!(
			PageKey::catalog(
				ApiVersion::OpenApi,
				"/tracks",
				&[
					("filter[id]", "1,2"),
					("include", "artists,albums.coverArt,credits"),
				]
			)
			.is_some()
		);
		for version in [ApiVersion::OpenApi, ApiVersion::V1, ApiVersion::Desktop] {
			for path in [
				"/tracks",
				"/tracks/5/playbackinfopostpaywall",
				"/tracks/1/lyrics",
				"/users/1/favorites/tracks",
				"/artists/me",
				"/albums/0",
				"/playlists/83",
				"/playlists/5/tracks",
				"/search",
				"/mixes/5/items",
				"/albums/1/tracks/other",
			] {
				assert!(PageKey::catalog(version, path, &[]).is_none());
			}
		}
	}
}
