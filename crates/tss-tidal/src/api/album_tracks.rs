use super::{ConfigurableTtlExpiry, TRACK_CACHE, TidalApi, clamp_weight};
use crate::error::TidalError;
use crate::models::{SearchResultItems, Track, share_cached_arc};
use moka::future::Cache;
use serde::Deserialize;
use std::sync::{Arc, LazyLock};

const PAGE_SIZE: u32 = 500;
const MAX_PAGES: usize = 20;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

type AlbumTracks = Arc<[Arc<Track>]>;
type CacheKey = (i64, Arc<str>, i64);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AlbumTrackPage {
	items: Vec<Track>,
	limit: Option<i32>,
	offset: Option<i32>,
	total_number_of_items: Option<i32>,
}

impl From<AlbumTrackPage> for SearchResultItems<Track> {
	fn from(page: AlbumTrackPage) -> Self {
		Self {
			items: page.items,
			limit: page.limit,
			offset: page.offset,
			total_number_of_items: page.total_number_of_items,
		}
	}
}

static ALBUM_TRACKS: LazyLock<Cache<CacheKey, AlbumTracks>> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|key: &CacheKey, tracks: &AlbumTracks| {
			let bytes = size_of::<CacheKey>()
				+ key.1.len()
				+ size_of_val(tracks.as_ref())
				+ tracks
					.iter()
					.map(|track| track.estimated_bytes())
					.sum::<usize>();
			clamp_weight(bytes)
		})
		.max_capacity(MAX_BYTES)
		.build()
});

impl TidalApi {
	pub async fn album_tracks_arc(
		&self,
		album_id: i64,
	) -> Result<Arc<[Arc<Track>]>, Arc<TidalError>> {
		let Some(user_id) = self.user_id().filter(|&id| id > 0) else {
			return Ok(self.fetch_album_tracks(album_id).await?.into());
		};
		let key = (user_id, self.session.country_code_arc(), album_id);
		if let Some(tracks) = ALBUM_TRACKS.get(&key).await {
			self.session
				.observe_cache_access("album_tracks", "hit", ALBUM_TRACKS.entry_count());
			return Ok(tracks);
		}
		self.session
			.observe_cache_access("album_tracks", "miss", ALBUM_TRACKS.entry_count());
		ALBUM_TRACKS
			.try_get_with(key, async {
				let tracks = self.fetch_album_tracks(album_id).await?;
				Ok(tracks
					.into_iter()
					.map(|track| share_cached_arc(&TRACK_CACHE, track.id, track))
					.collect())
			})
			.await
	}

	async fn fetch_album_tracks(&self, album_id: i64) -> Result<Vec<Arc<Track>>, TidalError> {
		let mut tracks = Vec::new();
		let mut total = None;
		for _ in 0..MAX_PAGES {
			let offset = tracks.len();
			let page = self
				.get_album_tracks(album_id, PAGE_SIZE, offset as u32)
				.await?;
			let received = page.items.len();
			if page.offset.is_some_and(|n| n != offset as i32)
				|| received > PAGE_SIZE as usize
				|| page.items.iter().any(|track| track.id <= 0)
			{
				return Err(TidalError::Unexpected("Invalid album track page".into()));
			}
			if let Some(count) = page.total_number_of_items {
				let count = usize::try_from(count)
					.map_err(|_| TidalError::Unexpected("Invalid album track total".into()))?;
				if total.is_some_and(|n| n != count) || count > PAGE_SIZE as usize * MAX_PAGES {
					return Err(TidalError::Unexpected("Invalid album track total".into()));
				}
				total = Some(count);
			}
			let next = offset + received;
			if total.is_some_and(|count| next > count || (received == 0 && next < count)) {
				return Err(TidalError::Unexpected("Incomplete album track list".into()));
			}
			if let Some(count) = total {
				tracks.reserve(count - offset);
			}
			tracks.extend(page.items.into_iter().map(|mut track| {
				track.shrink_for_cache();
				Arc::new(track)
			}));
			let limit = page
				.limit
				.filter(|&n| n > 0)
				.map_or(PAGE_SIZE, |n| n as u32);
			if total.map_or(received < limit as usize, |n| n == next) {
				return Ok(tracks);
			}
		}
		Err(TidalError::Unexpected("Too many album track pages".into()))
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::atomic::{AtomicUsize, Ordering};

	fn album_api(server: &MockServer, country: &str, user: i64) -> TidalApi {
		let mut api = browsing_api(server, country);
		Arc::get_mut(&mut api.session)
			.expect("unique session")
			.user_id = Some(user);
		api
	}

	#[tokio::test]
	async fn album_tracks_coalesce_and_keep_disc_order_across_pages() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/albums/971010/tracks?"));
				assert!(req.path.contains("limit=500"));
				if req.path.contains("offset=0") {
					MockResponse::json(
						200,
						r#"{"limit":2,"offset":0,"totalNumberOfItems":3,
						"items":[{"id":971014},{"id":971012}]}"#,
					)
				} else {
					assert!(req.path.contains("offset=2"));
					MockResponse::json(
						200,
						r#"{"limit":2,"offset":2,"totalNumberOfItems":3,
						"items":[{"id":971013}]}"#,
					)
				}
			}
		})
		.await;
		let api = album_api(&server, "TRACKS_ORDER", 1);
		let (a, b) = tokio::join!(api.album_tracks_arc(971010), api.album_tracks_arc(971010));
		let (a, b) = (a.expect("album"), b.expect("coalesced request"));
		let cached = api.album_tracks_arc(971010).await.expect("cached");
		assert!(Arc::ptr_eq(&a, &b));
		assert!(Arc::ptr_eq(&a, &cached));
		assert!(a.iter().map(|track| track.id).eq([971014, 971012, 971013]));
		assert!(Arc::ptr_eq(
			&a[0],
			&TRACK_CACHE.get(&971014).expect("shared track")
		));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn incomplete_album_and_failed_pages_are_retried() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if req.path.contains("offset=0") {
					return MockResponse::json(
						200,
						r#"{"totalNumberOfItems":2,"items":[{"id":971021}]}"#,
					);
				}
				assert!(req.path.contains("offset=1"));
				match call {
					1 => MockResponse::json(200, r#"{"items":[]}"#),
					3 => MockResponse::json(404, "{}"),
					_ => MockResponse::json(200, r#"{"items":[{"id":971022}]}"#),
				}
			}
		})
		.await;
		let api = album_api(&server, "TRACKS_RETRY", 1);
		assert!(api.album_tracks_arc(971020).await.is_err());
		assert!(!TRACK_CACHE.contains_key(&971021));
		assert!(api.album_tracks_arc(971020).await.is_err());
		assert!(!TRACK_CACHE.contains_key(&971021));
		let tracks = api.album_tracks_arc(971020).await.expect("complete retry");
		assert_eq!(tracks.len(), 2);
		assert_eq!(calls.load(Ordering::SeqCst), 6);
	}

	#[tokio::test]
	async fn malformed_pages_do_not_cache_default_values() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				let body = match call {
					0 => "{}",
					1 => r#"{"items":[{}]}"#,
					_ => r#"{"items":[],"totalNumberOfItems":0}"#,
				};
				MockResponse::json(200, body)
			}
		})
		.await;
		let api = album_api(&server, "TRACKS_MALFORMED", 1);
		assert!(api.album_tracks_arc(971040).await.is_err());
		assert!(api.album_tracks_arc(971040).await.is_err());
		assert!(
			api.album_tracks_arc(971040)
				.await
				.expect("empty")
				.is_empty()
		);
		assert!(
			api.album_tracks_arc(971040)
				.await
				.expect("cached")
				.is_empty()
		);
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn missing_items_cannot_finish_an_album_but_an_empty_array_can() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if req.path.contains("offset=0") {
					return MockResponse::json(200, r#"{"limit":1,"items":[{"id":971051}]}"#);
				}
				assert!(req.path.contains("offset=1"));
				let body = if call == 1 { "{}" } else { r#"{"items":[]}"# };
				MockResponse::json(200, body)
			}
		})
		.await;
		let api = album_api(&server, "TRACKS_END", 1);
		assert!(api.album_tracks_arc(971050).await.is_err());
		assert!(!TRACK_CACHE.contains_key(&971051));
		let tracks = api.album_tracks_arc(971050).await.expect("complete retry");
		let cached = api.album_tracks_arc(971050).await.expect("cached");
		assert_eq!(tracks.len(), 1);
		assert!(Arc::ptr_eq(&tracks, &cached));
		assert_eq!(calls.load(Ordering::SeqCst), 4);
	}

	#[tokio::test]
	async fn unidentified_sessions_do_not_share_albums_or_publish_tracks() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move { MockResponse::json(200, r#"{"items":[{"id":971061}]}"#) }
		})
		.await;
		for _ in 0..2 {
			let api = browsing_api(&server, "TRACKS_ANONYMOUS");
			let tracks = api.album_tracks_arc(971060).await.expect("uncached");
			assert_eq!(tracks.len(), 1);
		}
		assert!(!TRACK_CACHE.contains_key(&971061));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn album_shares_only_tracks_with_identical_metadata() {
		let server = MockServer::start(move |_: MockRequest| async move {
			MockResponse::json(
				200,
				r#"{"items":[{"id":971071},{"id":971072,"album":{"id":971070}},
				{"id":971073,"mediaMetadata":{"tags":["HIRES_LOSSLESS"]}}]}"#,
			)
		})
		.await;
		let loose = [971071, 971072, 971073].map(|id| {
			Track {
				id,
				..Track::default()
			}
			.into_cached_arc()
		});
		let api = album_api(&server, "TRACKS_MATCH", 1);
		let tracks = api.album_tracks_arc(971070).await.expect("album");
		assert!(Arc::ptr_eq(&tracks[0], &loose[0]));
		assert!(!Arc::ptr_eq(&tracks[1], &loose[1]));
		assert_eq!(tracks[1].album.id, 971070);
		assert!(!Arc::ptr_eq(&tracks[2], &loose[2]));
		assert!(tracks[2].media_metadata.is_some());
		for track in loose {
			let cached = TRACK_CACHE.get(&track.id).expect("loose track");
			assert!(Arc::ptr_eq(&track, &cached));
		}
	}

	#[tokio::test]
	async fn album_order_is_scoped_and_never_rebuilt_from_loose_tracks() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				MockResponse::json(
					200,
					format!(r#"{{"items":[{{"id":971031,"title":"{call}"}}]}}"#),
				)
			}
		})
		.await;
		for (country, user, title) in [
			("TRACKS_A", 1, "0"),
			("TRACKS_B", 1, "1"),
			("TRACKS_B", 2, "2"),
		] {
			let api = album_api(&server, country, user);
			let tracks = api.album_tracks_arc(971030).await.expect("scoped album");
			assert_eq!(tracks[0].title, title);
		}
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}
}
