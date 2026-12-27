use super::{ConfigurableTtlExpiry, TidalApi, clamp_weight};
use crate::error::TidalError;
use crate::models::Track;
use moka::future::Cache;
use std::sync::{Arc, LazyLock};

const PAGE_SIZE: u32 = 500;
const MAX_PAGES: usize = 20;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

type AlbumTracks = Arc<[Arc<Track>]>;
type CacheKey = (Option<i64>, Arc<str>, i64);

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
		let key = (self.user_id(), self.session.country_code_arc(), album_id);
		ALBUM_TRACKS
			.try_get_with(key, self.fetch_album_tracks(album_id))
			.await
	}

	async fn fetch_album_tracks(&self, album_id: i64) -> Result<AlbumTracks, TidalError> {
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
			if (next == 0 && total.is_none())
				|| total.is_some_and(|count| next > count || (received == 0 && next < count))
			{
				return Err(TidalError::Unexpected("Incomplete album track list".into()));
			}
			if offset == 0 {
				tracks = page.items;
				if let Some(count) = total {
					tracks.reserve(count - next);
				}
			} else {
				tracks.extend(page.items);
			}
			let limit = page
				.limit
				.filter(|&n| n > 0)
				.map_or(PAGE_SIZE, |n| n as u32);
			if total.map_or(received < limit as usize, |n| n == next) {
				return Ok(tracks.into_iter().map(Track::into_cached_arc).collect());
			}
		}
		Err(TidalError::Unexpected("Too many album track pages".into()))
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::api::TRACK_CACHE;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::atomic::{AtomicUsize, Ordering};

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
		let api = browsing_api(&server, "TRACKS_ORDER");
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
		let api = browsing_api(&server, "TRACKS_RETRY");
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
		let api = browsing_api(&server, "TRACKS_MALFORMED");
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
			let mut api = browsing_api(&server, country);
			Arc::get_mut(&mut api.session)
				.expect("unique session")
				.user_id = Some(user);
			let tracks = api.album_tracks_arc(971030).await.expect("scoped album");
			assert_eq!(tracks[0].title, title);
		}
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}
}
