use super::openapi::Link;
use super::pagination::{self, Continuation, Pager};
use super::{
	ARTIST_BIO_CACHE, CollectionPage, DetailCache, LYRICS_CACHE, TRACK_CONTRIBUTORS_CACHE, TidalApi,
};
use crate::error::TidalError;
use crate::models::{ArtistBio, JsonApiResource, Lyrics, TrackContributor};
use crate::session::ApiVersion;
use crate::stack_buf::{IntBuf, StackStr};
use reqwest::Method;
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Deserialize)]
struct Relationship<L, T> {
	data: L,
	included: Option<Vec<JsonApiResource<T>>>,
	#[serde(default)]
	links: Continuation,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Text {
	technical_status: String,
	text: Option<String>,
	lrc_text: Option<String>,
	provider: Option<Provider>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Provider {
	name: Option<String>,
	source: String,
	common_track_id: Option<String>,
	lyrics_id: Option<String>,
}

impl Text {
	fn ready(self, track_id: i64) -> Option<Lyrics> {
		if self.technical_status != "OK" {
			return None;
		}
		let lyrics = self.text.unwrap_or_default();
		let subtitles = self.lrc_text.unwrap_or_default();
		if lyrics.is_empty() && subtitles.is_empty() {
			return None;
		}
		let mut result = Lyrics {
			track_id,
			lyrics,
			subtitles,
			..Default::default()
		};
		if let Some(p) = self.provider {
			result.lyrics_provider = p.name.unwrap_or(p.source);
			result.provider_commontrack_id = p.common_track_id.unwrap_or_default();
			result.provider_lyrics_id = p.lyrics_id.unwrap_or_default();
		}
		Some(result)
	}
}

fn incomplete() -> TidalError {
	TidalError::Unexpected("Incomplete Tidal relationship data".into())
}

impl TidalApi {
	async fn cached_detail<T: ?Sized + Send + Sync + 'static>(
		&self,
		cache: &DetailCache<T>,
		name: &'static str,
		id: i64,
		fetch: impl Future<Output = Result<Arc<T>, TidalError>>,
	) -> Result<Arc<T>, TidalError> {
		let key = (self.session.country_code_arc(), id);
		if let Some(value) = cache.get(&key).await {
			self.session
				.observe_cache_access(name, "hit", cache.entry_count());
			return Ok(value);
		}
		self.session
			.observe_cache_access(name, "miss", cache.entry_count());
		cache
			.try_get_with(key, async {
				let value = fetch.await?;
				self.session
					.observe_cache_access(name, "insert", cache.entry_count());
				Ok(value)
			})
			.await
			.map_err(TidalError::from_shared)
	}

	async fn detail_v1<T: DeserializeOwned>(
		&self,
		path: &str,
		query: Option<&[(&str, &str)]>,
	) -> Result<Option<T>, TidalError> {
		match self
			.session
			.request(Method::GET, path, query, None, ApiVersion::V1)
			.await
		{
			Ok(detail) => Ok(Some(detail)),
			Err(TidalError::ResourceNotFound(..) | TidalError::ApiError(405 | 410, _)) => Ok(None),
			Err(TidalError::Parse(error)) if error.is_data() => Ok(None),
			Err(error) => Err(error),
		}
	}

	pub async fn get_artist_bio_arc(&self, artist_id: i64) -> Result<Arc<ArtistBio>, TidalError> {
		self.cached_detail(&ARTIST_BIO_CACHE, "artist_bio", artist_id, async {
			let mut path = StackStr::<64>::new();
			path.push_str("/artists/");
			path.push_i64(artist_id);
			path.push_str("/bio");
			if let Some(bio) = self.detail_v1::<ArtistBio>(path.as_str(), None).await?
				&& !bio.text.trim().is_empty()
			{
				return Ok(Arc::new(bio));
			}
			let mut path = StackStr::<64>::new();
			path.push_str("/artists/");
			path.push_i64(artist_id);
			path.push_str("/relationships/biography");
			let doc: Relationship<Option<Link>, ArtistBio> =
				pagination::request(self, path.as_str(), &[("include", "biography")], None).await?;
			let link = doc.data.ok_or_else(|| {
				TidalError::ResourceNotFound("biography".into(), artist_id.to_string())
			})?;
			doc.included
				.into_iter()
				.flatten()
				.find(|item| {
					link.kind == "artistBiographies"
						&& item.r#type == link.kind
						&& item.id == link.id
				})
				.map(|item| Arc::new(item.attributes))
				.ok_or_else(incomplete)
		})
		.await
	}

	pub async fn get_artist_bio(&self, artist_id: i64) -> Result<ArtistBio, TidalError> {
		self.get_artist_bio_arc(artist_id)
			.await
			.map(|bio| (*bio).clone())
	}

	async fn track_details<T: DeserializeOwned>(
		&self,
		track_id: i64,
		kind: &'static str,
		mut accept: impl FnMut(T) -> bool,
	) -> Result<(), TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/tracks/");
		path.push_i64(track_id);
		path.push_str("/relationships/");
		path.push_str(kind);
		let mut pager = Pager::default();
		loop {
			let doc: Relationship<Vec<Link>, T> =
				pagination::request(self, path.as_str(), &[("include", kind)], pager.cursor())
					.await?;
			let values = doc.included.unwrap_or_default();
			if doc
				.data
				.iter()
				.any(|link| link.kind != kind || link.id.is_empty())
			{
				return Err(incomplete());
			}
			if values.len() == doc.data.len()
				&& values
					.iter()
					.zip(&doc.data)
					.all(|(item, link)| item.r#type == kind && item.id == link.id)
			{
				for item in values {
					if accept(item.attributes) {
						return Ok(());
					}
				}
			} else {
				let mut by_id: HashMap<_, _> = values
					.into_iter()
					.filter(|item| item.r#type == kind)
					.map(|item| (item.id, item.attributes))
					.collect();
				for link in doc.data {
					if accept(by_id.remove(&link.id).ok_or_else(incomplete)?) {
						return Ok(());
					}
				}
			}
			if !pager.advance(doc.links)? {
				return Ok(());
			}
		}
	}

	pub async fn get_lyrics_arc(&self, track_id: i64) -> Result<Arc<Lyrics>, TidalError> {
		self.cached_detail(&LYRICS_CACHE, "lyrics", track_id, async {
			let mut result = None;
			self.track_details(track_id, "lyrics", |text: Text| {
				result = text.ready(track_id);
				result.is_some()
			})
			.await?;
			result
				.map(Arc::new)
				.ok_or_else(|| TidalError::ResourceNotFound("lyrics".into(), track_id.to_string()))
		})
		.await
	}

	pub async fn get_lyrics(&self, track_id: i64) -> Result<Lyrics, TidalError> {
		self.get_lyrics_arc(track_id)
			.await
			.map(|lyrics| (*lyrics).clone())
	}

	async fn contributors_v1(
		&self,
		track_id: i64,
	) -> Result<Option<Vec<TrackContributor>>, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/tracks/");
		path.push_i64(track_id);
		path.push_str("/contributors");
		let mut credits = Vec::new();
		let mut expected = None;
		for _ in 0..512 {
			let start = credits.len();
			let mut offset = IntBuf::new();
			let query = [("offset", offset.format_u64(start as u64))];
			let Some(page) = self
				.detail_v1::<CollectionPage<TrackContributor>>(
					path.as_str(),
					(start > 0).then_some(&query),
				)
				.await?
			else {
				return Ok(None);
			};
			if page.offset.is_some_and(|n| usize::try_from(n) != Ok(start))
				|| page
					.items
					.iter()
					.any(|credit| credit.name.trim().is_empty() || credit.role.trim().is_empty())
			{
				return Ok(None);
			}
			if let Some(total) = page.total_number_of_items {
				let Ok(total) = usize::try_from(total) else {
					return Ok(None);
				};
				if expected.is_some_and(|n| n != total) {
					return Ok(None);
				}
				expected = Some(total);
			}
			let received = page.items.len();
			let end = start + received;
			if expected.is_some_and(|n| end > n || (received == 0 && end < n))
				|| (start > 0
					&& received > 0 && page.offset.is_none()
					&& credits.ends_with(&page.items))
			{
				return Ok(None);
			}
			if start == 0 {
				credits = page.items;
				if let Some(total) = expected {
					credits.reserve(total.min(10_000).saturating_sub(received));
				}
			} else {
				credits.extend(page.items);
			}
			let done = expected.map_or_else(
				|| {
					page.limit
						.is_none_or(|limit| limit <= 0 || received < limit as usize)
				},
				|total| end == total,
			);
			if done {
				return Ok(Some(credits));
			}
		}
		Ok(None)
	}

	pub async fn get_track_contributors_arc(
		&self,
		track_id: i64,
	) -> Result<Arc<[TrackContributor]>, TidalError> {
		self.cached_detail(
			&TRACK_CONTRIBUTORS_CACHE,
			"track_contributors",
			track_id,
			async {
				if let Some(credits) = self.contributors_v1(track_id).await? {
					return Ok(Arc::from(credits));
				}
				let mut credits = Vec::new();
				self.track_details(track_id, "credits", |credit: TrackContributor| {
					credits.push(credit);
					false
				})
				.await?;
				Ok(Arc::from(credits))
			},
		)
		.await
	}

	pub async fn get_track_contributors(
		&self,
		track_id: i64,
	) -> Result<Vec<TrackContributor>, TidalError> {
		self.get_track_contributors_arc(track_id)
			.await
			.map(|items| items.to_vec())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::api::tests::browsing_api;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::atomic::{AtomicUsize, Ordering};

	#[tokio::test]
	async fn complete_v1_details_share_one_fetch_per_country() -> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
				assert_eq!(req.method, "GET");
				if req.path.starts_with("/artists/854733/bio?") {
					return MockResponse::json(200, r#"{"text":"Bio","summary":"Short","source":"Editor","lastUpdated":"2025-07-20"}"#);
				}
				assert!(req.path.starts_with("/tracks/854733/contributors?"));
				assert!(!req.path.contains("offset="));
				MockResponse::json(200, r#"{"items":[{"name":"First","role":"Guitar"},{"name":"Second","role":"Bass"}],"limit":2,"offset":0,"totalNumberOfItems":2}"#)
			}
		}).await;
		let api = browsing_api(&server, "US");
		let (bio, same, credits, again) = tokio::try_join!(
			api.get_artist_bio_arc(854733),
			api.get_artist_bio_arc(854733),
			api.get_track_contributors_arc(854733),
			api.get_track_contributors_arc(854733),
		)?;
		assert!(Arc::ptr_eq(&bio, &same));
		assert!(Arc::ptr_eq(&credits, &again));
		assert_eq!(bio.text, "Bio");
		assert_eq!(bio.source.as_deref(), Some("Editor"));
		assert_eq!(bio.last_updated.as_deref(), Some("2025-07-20"));
		assert_eq!(bio.summary.as_deref(), Some("Short"));
		assert_eq!(credits.len(), 2);
		assert_eq!(credits[1].role, "Bass");
		assert_eq!(calls.load(Ordering::Relaxed), 2);
		let other = browsing_api(&server, "GB")
			.get_track_contributors_arc(854733)
			.await?;
		assert!(!Arc::ptr_eq(&credits, &other));
		assert_eq!(calls.load(Ordering::Relaxed), 3);
		Ok(())
	}

	#[tokio::test]
	async fn v1_pages_keep_order_and_discard_incomplete_results_before_fallback()
	-> Result<(), TidalError> {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/artists/854735/bio?") {
				return MockResponse::json(410, "{}");
			}
			if req.path.starts_with("/artists/854735/relationships/biography?") {
				return MockResponse::json(200, r#"{"data":{"type":"artistBiographies","id":"1"},
					"included":[{"id":"1","type":"artistBiographies","attributes":{"text":"Public biography"}}]}"#);
			}
			if req.path.starts_with("/tracks/854735/relationships/credits?") {
				return MockResponse::json(200, r#"{"data":[{"type":"credits","id":"x"}],
					"included":[{"id":"x","type":"credits","attributes":{"name":"Public credit","role":"Writer"}}]}"#);
			}
			assert!(req.path.contains("/contributors?"));
			if !req.path.contains("offset=") {
				return MockResponse::json(200, r#"{"offset":0,"limit":10,"totalNumberOfItems":3,
					"items":[{"name":"A","role":"Bass"},{"name":"B","role":"Writer"}]}"#);
			}
			assert!(req.path.contains("offset=2"));
			if req.path.starts_with("/tracks/854735/") {
				MockResponse::json(200, r#"{"offset":2,"items":[]}"#)
			} else {
				MockResponse::json(200, r#"{"offset":2,"items":[{"name":"A","role":"Bass"}]}"#)
			}
		}).await;
		let api = browsing_api(&server, "GB");
		let complete = api.get_track_contributors_arc(854734).await?;
		assert!(
			complete
				.iter()
				.map(|credit| credit.name.as_str())
				.eq(["A", "B", "A"])
		);
		let fallback = api.get_track_contributors_arc(854735).await?;
		assert_eq!(fallback.len(), 1);
		assert_eq!(fallback[0].name, "Public credit");
		assert_eq!(
			api.get_artist_bio_arc(854735).await?.text,
			"Public biography"
		);
		Ok(())
	}

	#[tokio::test]
	async fn detail_errors_do_not_start_a_second_api_request() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
				if req.path.starts_with("/artists/854736/bio?") {
					MockResponse::json(403, "{}")
				} else if req.path.starts_with("/tracks/854737/contributors?") {
					MockResponse::json(429, "{}").with_header("Retry-After", "123")
				} else {
					MockResponse::json(503, "{}")
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		api.session
			.options
			.write()
			.expect("options")
			.max_http_retries = Some(0);
		assert!(matches!(
			api.get_artist_bio_arc(854736).await,
			Err(TidalError::ApiError(403, _))
		));
		assert!(matches!(
			api.get_track_contributors_arc(854737).await,
			Err(TidalError::RateLimitAfter(123))
		));
		assert!(matches!(
			api.get_track_contributors_arc(854738).await,
			Err(TidalError::ApiError(503, _))
		));
		assert_eq!(calls.load(Ordering::Relaxed), 3);
	}

	#[tokio::test]
	async fn credits_coalesce_concurrent_pages_and_follow_relationship_order() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |request: MockRequest| {
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
				if request.path.starts_with("/tracks/854731/contributors?") {
					return MockResponse::json(404, "{}");
				}
				assert!(
					request
						.path
						.starts_with("/tracks/854731/relationships/credits?")
				);
				assert!(request.path.contains("include=credits"));
				if request.path.contains("page%5Bcursor%5D=next%2B") {
					return MockResponse::json(
						200,
						r#"{"data":[{"type":"credits","id":"c"}],
						"included":[{"type":"credits","id":"c","attributes":{"name":"Third","role":"Drums"}}]}"#,
					);
				}
				MockResponse::json(
					200,
					r#"{"data":[{"type":"credits","id":"b"},{"type":"credits","id":"a"}],
					"links":{"meta":{"nextCursor":"next+"}},
					"included":[{"type":"credits","id":"a","attributes":{"name":"Second","role":"Bass"}},
					{"type":"credits","id":"b","attributes":{"name":"First","role":"Guitar"}}]}"#,
				)
			}
		})
		.await;
		let api = browsing_api(&server, "GB");
		let (a, b) = tokio::try_join!(
			api.get_track_contributors_arc(854731),
			api.get_track_contributors_arc(854731)
		)
		.expect("complete credits");
		assert!(Arc::ptr_eq(&a, &b));
		assert!(
			a.iter()
				.map(|c| c.name.as_str())
				.eq(["First", "Second", "Third"])
		);
		assert_eq!(calls.load(Ordering::Relaxed), 3);
	}

	#[tokio::test]
	async fn missing_and_incomplete_details_never_enter_the_cache() {
		let attempts = AtomicUsize::new(0);
		let server = MockServer::start(move |request: MockRequest| {
			let public = request.path.contains("/relationships/");
			let n = public.then(|| attempts.fetch_add(1, Ordering::Relaxed));
			async move {
				let Some(n) = n else {
					return MockResponse::json(200, "{}");
				};
				if request.path.contains("biography") {
					return MockResponse::json(200, r#"{"data":null}"#);
				}
				if n == 0 {
					MockResponse::json(200, r#"{"data":[{"type":"credits","id":"a"}]}"#)
				} else {
					MockResponse::json(200, r#"{"data":[]}"#)
				}
			}
		})
		.await;
		let api = browsing_api(&server, "GB");
		assert!(api.get_track_contributors_arc(854732).await.is_err());
		assert!(
			api.get_track_contributors_arc(854732)
				.await
				.expect("retry")
				.is_empty()
		);
		assert!(matches!(
			api.get_artist_bio_arc(854732).await,
			Err(TidalError::ResourceNotFound(..))
		));
	}

	#[tokio::test]
	async fn text_uses_first_ready_link_and_retains_unsynced_metadata() {
		let server = MockServer::start(|request: MockRequest| async move {
			assert!(request.path.contains("include=lyrics"));
			MockResponse::json(200,r#"{"data":[{"type":"lyrics","id":"a"},{"type":"lyrics","id":"b"}],
				"included":[{"type":"lyrics","id":"a","attributes":{"technicalStatus":"PENDING","text":"partial"}},
				{"type":"lyrics","id":"b","attributes":{"technicalStatus":"OK","text":"test","provider":{"source":"TIDAL"}}}]}"#)
		}).await;
		let result = browsing_api(&server, "DE")
			.get_lyrics_arc(854733)
			.await
			.expect("ready result");
		assert_eq!(result.lyrics_provider, "TIDAL");
		assert_eq!(result.lyrics, "test");
		assert!(result.subtitles.is_empty());
	}
}
