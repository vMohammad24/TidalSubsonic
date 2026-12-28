use super::openapi::Link;
use super::pagination::{self, Continuation, Pager};
use super::{ARTIST_BIO_CACHE, DetailCache, LYRICS_CACHE, TRACK_CONTRIBUTORS_CACHE, TidalApi};
use crate::error::TidalError;
use crate::models::{ArtistBio, JsonApiResource, Lyrics, TrackContributor};
use crate::stack_buf::StackStr;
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

	pub async fn get_artist_bio_arc(&self, artist_id: i64) -> Result<Arc<ArtistBio>, TidalError> {
		self.cached_detail(&ARTIST_BIO_CACHE, "artist_bio", artist_id, async {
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

	pub async fn get_track_contributors_arc(
		&self,
		track_id: i64,
	) -> Result<Arc<[TrackContributor]>, TidalError> {
		self.cached_detail(
			&TRACK_CONTRIBUTORS_CACHE,
			"track_contributors",
			track_id,
			async {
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
	async fn credits_coalesce_concurrent_pages_and_follow_relationship_order() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |request: MockRequest| {
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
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
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn missing_and_incomplete_details_never_enter_the_cache() {
		let attempts = AtomicUsize::new(0);
		let server = MockServer::start(move |request: MockRequest| {
			let n = attempts.fetch_add(1, Ordering::Relaxed);
			async move {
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
