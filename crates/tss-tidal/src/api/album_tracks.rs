use super::{CollectionPage, TRACK_CACHE, TidalApi, cache_ttl, clamp_weight, encode_path_segment};
use crate::error::TidalError;
use crate::models::{Playlist, SearchResultItems, Track, share_cached_arc};
use crate::session::ApiVersion;
use crate::stack_buf::{IntBuf, StackStr};
use moka::future::Cache;
use moka::ops::compute::Op;
use reqwest::Method;
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;

const V1_PAGE_SIZE: u32 = 1_000;
const MAX_TRACK_PAGES: usize = 512;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const PLAYLIST_RECHECK: Duration = Duration::from_secs(5);

type Tracks = Arc<[Arc<Track>]>;
type CacheKey = (i64, Arc<str>, Listing);
pub(super) type Header = (Instant, Playlist);
type PlaylistOrder = Arc<tokio::sync::Mutex<Option<Box<[Weak<Header>]>>>>;
type OwnerIndex = moka::sync::Cache<(i64, Arc<str>), PlaylistOrder>;

const MAX_INDEXED_PLAYLISTS: usize = 256;
static OWNER_INDEX: LazyLock<OwnerIndex> = LazyLock::new(|| {
	moka::sync::Cache::builder()
		.max_capacity(128)
		.time_to_live(PLAYLIST_RECHECK.min(cache_ttl()))
		.build()
});

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum Listing {
	Album(i64),
	Playlist(Uuid),
	Top(i64, u32),
	Recommendations(i64, u32),
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Revision {
	modified: i64,
	count: i32,
}

impl Revision {
	fn of(playlist: &Playlist) -> Option<Self> {
		Some(Self {
			modified: chrono::DateTime::parse_from_rfc3339(playlist.last_updated.as_deref()?)
				.ok()?
				.timestamp_nanos_opt()?,
			count: playlist.number_of_tracks,
		})
	}
}

#[derive(Clone)]
struct Snapshot {
	revision: Option<Revision>,
	summary: Option<Arc<Header>>,
	tracks: Tracks,
	resolved: bool,
}

impl Snapshot {
	fn shared(tracks: Vec<Arc<Track>>) -> Tracks {
		tracks
			.into_iter()
			.map(|track| share_cached_arc(&TRACK_CACHE, track.id, track))
			.collect()
	}

	fn header(&self, id: &str) -> Option<&Playlist> {
		let (checked, playlist) = self.summary.as_deref()?;
		(checked.elapsed() < PLAYLIST_RECHECK && playlist.uuid == id).then_some(playlist)
	}
}

struct ListExpiry;

impl moka::Expiry<CacheKey, Snapshot> for ListExpiry {
	fn expire_after_create(&self, _: &CacheKey, value: &Snapshot, _: Instant) -> Option<Duration> {
		Some(if value.summary.is_some() && value.revision.is_none() {
			cache_ttl().min(PLAYLIST_RECHECK)
		} else {
			cache_ttl()
		})
	}

	fn expire_after_update(
		&self,
		key: &CacheKey,
		value: &Snapshot,
		now: Instant,
		_: Option<Duration>,
	) -> Option<Duration> {
		self.expire_after_create(key, value, now)
	}
}

static LISTS: LazyLock<Cache<CacheKey, Snapshot>> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ListExpiry)
		.weigher(|key: &CacheKey, page: &Snapshot| {
			let bytes = size_of::<CacheKey>()
				+ size_of::<Snapshot>()
				+ key.1.len()
				+ page.summary.as_deref().map_or(0, |entry| {
					size_of_val(entry) + entry.1.heap_bytes() + 2 * size_of::<usize>()
				}) + size_of_val(page.tracks.as_ref())
				+ page
					.tracks
					.iter()
					.map(|track| track.estimated_bytes())
					.sum::<usize>();
			clamp_weight(bytes)
		})
		.max_capacity(MAX_BYTES)
		.build()
});

#[derive(Clone, Copy)]
pub(super) enum TrackSource<'a> {
	Album(i64),
	Playlist(&'a str),
}

fn valid_track(track: &Track) -> bool {
	track.id > 0
		&& !track.title.trim().is_empty()
		&& track.duration > 0
		&& track.track_number > 0
		&& track.volume_number > 0
		&& track.album.id > 0
		&& !track.album.title.trim().is_empty()
		&& std::iter::once(&track.artist)
			.chain(&track.artists)
			.chain(&track.album.artist)
			.chain(track.album.artists.iter().flatten())
			.all(|artist| artist.id > 0 && !artist.name.trim().is_empty())
}

pub(super) fn shared_track(mut track: Track) -> Arc<Track> {
	track.shrink_for_cache();
	Arc::new(track)
}

impl TidalApi {
	pub(super) async fn v1_ordered_tracks<T>(
		&self,
		source: TrackSource<'_>,
		limit: u32,
		offset: u32,
		mut expected: Option<i32>,
		map: impl Fn(Track) -> T,
	) -> Result<Option<SearchResultItems<T>>, TidalError> {
		let mut path = StackStr::<96>::new();
		match source {
			TrackSource::Playlist(id) => {
				path.push_str("/playlists/");
				path.push_str(&encode_path_segment(id)?);
			}
			TrackSource::Album(id) => {
				path.push_str("/albums/");
				path.push_i64(id);
			}
		}
		path.push_str("/tracks");
		let mut items = Vec::new();
		let mut next = offset;
		for _ in 0..MAX_TRACK_PAGES {
			let requested = V1_PAGE_SIZE.min(limit - (next - offset));
			let mut limit_buf = IntBuf::new();
			let mut offset_buf = IntBuf::new();
			let result = self
				.session
				.request::<CollectionPage<Track>>(
					Method::GET,
					path.as_str(),
					Some(&[
						("limit", limit_buf.format_u32(requested)),
						("offset", offset_buf.format_u32(next)),
					]),
					None,
					ApiVersion::V1,
				)
				.await;
			let page = match result {
				Ok(page) => page,
				Err(
					TidalError::Parse(_)
					| TidalError::ResourceNotFound(..)
					| TidalError::ApiError(400 | 404 | 405 | 410 | 422 | 501, _),
				) => return Ok(None),
				Err(error) => return Err(error),
			};
			let (Some(total), Some(start), Some(cap)) =
				(page.total_number_of_items, page.offset, page.limit)
			else {
				return Ok(None);
			};
			if total < 0
				|| expected.is_some_and(|n| n != total)
				|| u32::try_from(start) != Ok(next)
				|| cap <= 0
			{
				return Ok(None);
			}
			expected = Some(total);
			let remaining = (total as u32).saturating_sub(next);
			let received = page.items.len();
			if received > requested.min(cap as u32).min(remaining) as usize
				|| (received == 0 && remaining != 0)
				|| page.items.iter().any(|track| {
					!valid_track(track)
						|| matches!(source, TrackSource::Album(id) if track.album.id != id)
				}) {
				return Ok(None);
			}
			let tracks = page.items.into_iter().map(&map);
			if items.is_empty() {
				items = tracks.collect();
				items.reserve((remaining.min(limit).min(10_000) as usize).saturating_sub(received));
			} else {
				items.extend(tracks);
			}
			next += received as u32;
			if next >= total as u32 || next - offset == limit {
				return Ok(Some(SearchResultItems {
					items,
					limit: i32::try_from(limit).ok(),
					offset: i32::try_from(offset).ok(),
					total_number_of_items: Some(total),
				}));
			}
		}
		Ok(None)
	}

	async fn ordered_tracks<F, Fut>(
		&self,
		listing: Listing,
		playlist: Option<(Revision, &Playlist)>,
		resolve_replacements: bool,
		fetch: F,
	) -> Result<Tracks, Arc<TidalError>>
	where
		F: Fn() -> Fut,
		Fut: Future<Output = Result<Vec<Arc<Track>>, TidalError>>,
	{
		let Some(account) = self.user_id().filter(|&id| id > 0) else {
			return Ok(fetch().await?.into());
		};
		let key = (account, self.session.country_code_arc(), listing);
		let revision = playlist.map(|(revision, _)| revision);
		let usable =
			|page: &Snapshot| page.revision == revision && (!resolve_replacements || page.resolved);
		let name = match listing {
			Listing::Album(_) => "album_tracks",
			Listing::Playlist(_) => "playlist_tracks",
			Listing::Top(..) => "top_tracks",
			Listing::Recommendations(..) => "recommendations",
		};
		let mut header = None;
		if let Some(page) = LISTS.get(&key).await {
			if usable(&page) {
				self.session
					.observe_cache_access(name, "hit", LISTS.entry_count());
				return Ok(page.tracks);
			}
			header = page
				.summary
				.filter(|h| h.0.elapsed() < PLAYLIST_RECHECK && Revision::of(&h.1) == revision);
			LISTS.invalidate(&key).await;
		}
		self.session
			.observe_cache_access(name, "miss", LISTS.entry_count());
		let page = LISTS
			.try_get_with(key, async {
				let started = Instant::now();
				let tracks = fetch().await?;
				Ok(Snapshot {
					revision,
					resolved: resolve_replacements
						|| revision.is_some_and(|r| r.count <= super::OPENAPI_PAGE_SIZE as i32),
					summary: header
						.or_else(|| playlist.map(|(_, p)| Arc::new((started, p.clone())))),
					tracks: Snapshot::shared(tracks),
				})
			})
			.await?;
		if !usable(&page) {
			return Ok(fetch().await?.into());
		}
		Ok(page.tracks)
	}

	pub async fn album_with_tracks(
		&self,
		album_id: i64,
	) -> Result<(Arc<super::Album>, Tracks), Arc<TidalError>> {
		let bulk = self.track_metadata.is_some() && !super::ALBUM_CACHE.contains_key(&album_id);
		tokio::try_join!(
			async { self.album_details(album_id, bulk).await.map_err(Arc::new) },
			self.ordered_tracks(Listing::Album(album_id), None, false, || {
				self.fetch_album_tracks(album_id, bulk)
			})
		)
	}

	pub async fn album_tracks_arc(&self, album_id: i64) -> Result<Tracks, Arc<TidalError>> {
		self.ordered_tracks(Listing::Album(album_id), None, false, || {
			self.fetch_album_tracks(album_id, false)
		})
		.await
	}

	pub async fn artist_top_tracks_arc(
		&self,
		artist_id: i64,
		limit: u32,
	) -> Result<Tracks, TidalError> {
		self.ordered_tracks(Listing::Top(artist_id, limit), None, false, || async {
			let page = self.get_artist_top_tracks(artist_id, limit, 0).await?;
			Ok(page.items.into_iter().map(shared_track).collect())
		})
		.await
		.map_err(TidalError::from_shared)
	}

	pub async fn track_recommendations_arc(
		&self,
		track_id: i64,
		limit: u32,
	) -> Result<Tracks, TidalError> {
		self.ordered_tracks(
			Listing::Recommendations(track_id, limit),
			None,
			false,
			|| async {
				let page = self.get_track_recommendations(track_id, limit, 0).await?;
				Ok(page
					.items
					.into_iter()
					.map(|item| shared_track(item.track))
					.collect())
			},
		)
		.await
		.map_err(TidalError::from_shared)
	}

	pub async fn playlist_tracks_arc(
		&self,
		playlist: &Playlist,
	) -> Result<Tracks, Arc<TidalError>> {
		self.playlist_tracks(playlist, false).await
	}

	pub async fn resolved_playlist_tracks_arc(
		&self,
		playlist: &Playlist,
	) -> Result<Tracks, Arc<TidalError>> {
		self.playlist_tracks(playlist, true).await
	}

	async fn playlist_tracks(
		&self,
		playlist: &Playlist,
		resolve_replacements: bool,
	) -> Result<Tracks, Arc<TidalError>> {
		let fetch = || async {
			if !resolve_replacements && playlist.number_of_tracks > super::OPENAPI_PAGE_SIZE as i32
			{
				self.fetch_large_playlist_tracks(playlist).await
			} else {
				self.fetch_playlist_tracks(&playlist.uuid).await
			}
		};
		let (Ok(id), Some(revision)) = (Uuid::try_parse(&playlist.uuid), Revision::of(playlist))
		else {
			return Ok(fetch().await?.into());
		};
		self.ordered_tracks(
			Listing::Playlist(id),
			Some((revision, playlist)),
			resolve_replacements,
			fetch,
		)
		.await
	}

	fn playlist_key(&self, id: &str) -> Option<CacheKey> {
		Some((
			self.user_id().filter(|id| *id > 0)?,
			self.session.country_code_arc(),
			Listing::Playlist(Uuid::try_parse(id).ok()?),
		))
	}

	pub(super) async fn owned_playlists(&self, user: i64) -> Result<Vec<Arc<Header>>, TidalError> {
		let slot = OWNER_INDEX.get_with(
			(user, self.session.country_code_arc()),
			PlaylistOrder::default,
		);
		let mut order = slot.lock().await;
		if let Some(refs) = order.as_deref()
			&& let Some(headers) = refs.iter().map(Weak::upgrade).collect::<Option<Vec<_>>>()
			&& headers.iter().all(|h| h.0.elapsed() < PLAYLIST_RECHECK)
		{
			return Ok(headers);
		}
		let checked = Instant::now();
		let headers: Vec<_> = self
			.fetch_user_playlists(user)
			.await?
			.into_iter()
			.map(|p| Arc::new((checked, p)))
			.collect();
		for header in &headers {
			self.remember_header(Arc::clone(header)).await;
		}
		*order = (headers.len() <= MAX_INDEXED_PLAYLISTS)
			.then(|| headers.iter().map(Arc::downgrade).collect());
		Ok(headers)
	}

	pub(super) fn forget_playlist_order(&self) {
		if let Some(user) = self.user_id() {
			OWNER_INDEX.invalidate(&(user, self.session.country_code_arc()));
		}
	}

	async fn remember_header(&self, header: Arc<Header>) {
		let (checked, playlist) = (header.0, &header.1);
		let (Some(key), Some(revision)) =
			(self.playlist_key(&playlist.uuid), Revision::of(playlist))
		else {
			return;
		};
		LISTS
			.entry(key)
			.and_compute_with(|entry| async move {
				let cached = entry.map(|e| e.into_value());
				if cached
					.as_ref()
					.and_then(|v| v.summary.as_deref())
					.is_some_and(|(at, _)| *at >= checked)
				{
					return Op::Nop;
				}
				let matching = cached.filter(|v| v.revision == Some(revision));
				Op::Put(Snapshot {
					revision: matching.as_ref().map(|_| revision),
					resolved: matching.as_ref().is_some_and(|v| v.resolved),
					summary: Some(header),
					tracks: matching.map(|v| v.tracks).unwrap_or_default(),
				})
			})
			.await;
	}

	async fn fetch_playlist_snapshot(&self, id: &str) -> Result<Snapshot, TidalError> {
		let checked = Instant::now();
		let (playlist, page) = tokio::try_join!(
			self.get_playlist(id),
			self.v1_ordered_tracks(TrackSource::Playlist(id), u32::MAX, 0, None, shared_track)
		)?;
		let revision = Revision::of(&playlist);
		let tracks = if revision.is_none() {
			Arc::default()
		} else {
			Snapshot::shared(self.checked_playlist_tracks(&playlist, page).await?)
		};
		Ok(Snapshot {
			revision,
			resolved: false,
			summary: Some(Arc::new((checked, playlist))),
			tracks,
		})
	}

	pub async fn playlist_for_read(&self, playlist_id: &str) -> Result<Playlist, TidalError> {
		let Some(key) = self.playlist_key(playlist_id) else {
			return self.get_playlist(playlist_id).await;
		};
		let entry = LISTS
			.entry_by_ref(&key)
			.or_try_insert_with(self.fetch_playlist_snapshot(playlist_id))
			.await
			.map_err(TidalError::from_shared)?;
		let page = entry.value();
		if let Some(playlist) = page.header(playlist_id) {
			if Revision::of(playlist).is_none() {
				LISTS.invalidate(&key).await;
			}
			return Ok(playlist.clone());
		}
		let checked = Instant::now();
		let playlist = self.get_playlist(playlist_id).await?;
		self.remember_header(Arc::new((checked, playlist.clone())))
			.await;
		Ok(playlist)
	}

	pub(super) async fn forget_playlist_tracks(&self, playlist_id: &str) {
		self.forget_playlist_order();
		if let Some(key) = self.playlist_key(playlist_id) {
			LISTS.invalidate(&key).await;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::api::openapi::{Document, Index, Link};
	use crate::api::relations::fixtures::{tracks as track_page, v1_tracks};
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use serde_json::json;
	use std::sync::atomic::{AtomicUsize, Ordering};

	fn album_api(server: &MockServer, country: &str, user: i64) -> TidalApi {
		let mut api = browsing_api(server, country);
		Arc::get_mut(&mut api.session)
			.expect("unique session")
			.user_id = Some(user);
		api
	}

	#[tokio::test]
	async fn unlisted_playlist_opens_once_with_parallel_header_and_tracks() {
		let id = Uuid::new_v4();
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let barrier = Arc::new(tokio::sync::Barrier::new(2));
		let server = MockServer::start(move |req: MockRequest| {
			let barrier = Arc::clone(&barrier);
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
				barrier.wait().await;
				let doc = if req.path.contains("/tracks?") {
					v1_tracks(8, 0, 1000, 3, &[4, 8, 4])
				} else {
					assert!(req.path.starts_with(&format!("/playlists/{id}?")));
					json!({"data":{"type":"playlists","id":id.to_string(),"attributes":{
						"name":"List","lastModifiedAt":"2026-12-27T10:00:00Z","numberOfTrackItems":3
					}}})
				};
				MockResponse::json(200, doc.to_string())
			}
		})
		.await;
		let api = album_api(&server, "US", 877894);
		let id = id.to_string();
		let read = || async {
			let playlist = api.playlist_for_read(&id).await.expect("playlist");
			api.playlist_tracks_arc(&playlist).await.expect("tracks")
		};
		let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
			tokio::join!(read(), read())
		})
		.await
		.expect("parallel reads");
		assert!(a.iter().map(|track| track.id).eq([4, 8, 4]));
		assert!(Arc::ptr_eq(&a, &b));
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn listing_supplies_headers_without_discarding_unchanged_tracks() {
		let id = Uuid::new_v4();
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::Relaxed);
			async move {
				let doc = if req.path.starts_with("/playlists?") {
					json!({"data":[{"type":"playlists","id":id.to_string(),"attributes":{
						"name":format!("List {n}"),"lastModifiedAt":"2026-12-27T10:00:00Z",
						"numberOfTrackItems":2
					}}]})
				} else {
					assert!(req.path.contains("/relationships/items?"));
					track_page(8217, &[3017, 3016])
				};
				MockResponse::json(200, doc.to_string())
			}
		})
		.await;
		let api = album_api(&server, "US", 877895);
		let id = id.to_string();
		let read = || async {
			let listed = api.get_user_playlists(877895).await.expect("listing");
			let playlist = api.playlist_for_read(&id).await.expect("summary");
			assert_eq!(playlist.title, listed.items[0].title);
			api.playlist_tracks_arc(&playlist).await.expect("tracks")
		};
		let tracks = read().await;
		assert!(tracks.iter().map(|t| t.id).eq([3017, 3016]));
		assert!(Arc::ptr_eq(&tracks, &read().await));
		assert_eq!(calls.load(Ordering::Relaxed), 2);
		api.forget_playlist_order();
		assert!(Arc::ptr_eq(&tracks, &read().await));
		assert_eq!(calls.load(Ordering::Relaxed), 3);
	}

	#[tokio::test]
	async fn listing_stays_available_while_tracks_are_loading_until_invalidated() {
		let id = Uuid::new_v4();
		let calls = Arc::new(AtomicUsize::new(0));
		let waiting = Arc::new(tokio::sync::Notify::new());
		let resume = Arc::new(tokio::sync::Notify::new());
		let observed = Arc::clone(&calls);
		let started = Arc::clone(&waiting);
		let release = Arc::clone(&resume);
		let server = MockServer::start(move |req: MockRequest| {
			let (calls, waiting, resume) = (observed.clone(), started.clone(), release.clone());
			async move {
				let doc = if req.path.starts_with("/playlists?") {
					calls.fetch_add(1, Ordering::Relaxed);
					json!({"data":[{"type":"playlists","id":id.to_string(),"attributes":{
						"name":"List","lastModifiedAt":"2026-12-27T10:00:00Z","numberOfTrackItems":2
					}}]})
				} else {
					waiting.notify_one();
					resume.notified().await;
					track_page(8217, &[3017, 3016])
				};
				MockResponse::json(200, doc.to_string())
			}
		})
		.await;
		let api = album_api(&server, "US", 877946);
		let listed = api.get_user_playlists(877946).await.expect("listing");
		let playlist = &listed.items[0];
		let verify = async {
			waiting.notified().await;
			let next = api
				.get_user_playlists(877946)
				.await
				.expect("concurrent listing");
			resume.notify_one();
			assert_eq!(next.items[0].uuid, playlist.uuid);
		};
		let (tracks, ()) = tokio::time::timeout(Duration::from_secs(5), async {
			tokio::join!(api.playlist_tracks_arc(playlist), verify)
		})
		.await
		.expect("concurrent requests");
		assert_eq!(tracks.expect("tracks").len(), 2);
		assert_eq!(calls.load(Ordering::Relaxed), 1);
		api.forget_playlist_tracks(&playlist.uuid).await;
		api.get_user_playlists(877946).await.expect("fresh listing");
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn resolved_tracks_replace_the_bulk_snapshot_before_filtered_edits() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::Relaxed);
			async move {
				let mut ids = (501..=521).collect::<Vec<_>>();
				let page = if n == 0 {
					assert!(req.path.contains("/tracks?"));
					v1_tracks(42, 0, 1000, 21, &ids)
				} else {
					assert!(req.path.contains("replaceMedia=items"));
					ids[1] = 777;
					track_page(42, &ids)
				};
				MockResponse::json(200, page.to_string())
			}
		})
		.await;
		let api = album_api(&server, "US", 877896);
		let playlist = Playlist {
			uuid: Uuid::new_v4().to_string(),
			number_of_tracks: 21,
			last_updated: Some("2026-12-27T10:00:00Z".into()),
			..Default::default()
		};
		let bulk = api.playlist_tracks_arc(&playlist).await.expect("bulk");
		assert_eq!(bulk[1].id, 502);
		let linked = api
			.resolved_playlist_tracks_arc(&playlist)
			.await
			.expect("linked");
		assert_eq!(linked[1].id, 777);
		api.remember_header(Arc::new((Instant::now(), playlist.clone())))
			.await;
		let cached = api.playlist_tracks_arc(&playlist).await.expect("shared");
		assert!(Arc::ptr_eq(&linked, &cached));
		let filtered = api
			.resolved_playlist_tracks_arc(&playlist)
			.await
			.expect("filtered");
		assert!(Arc::ptr_eq(&linked, &filtered));
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn playlist_headers_are_scoped_expire_and_bypass_the_edit_path() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.method == "PATCH" {
				return MockResponse::json(200, "{}");
			}
			MockResponse::json(404, "{}")
		})
		.await;
		let api = album_api(&server, "US", 877892);
		let id = Uuid::new_v4();
		let playlist = Playlist {
			uuid: id.to_string(),
			last_updated: Some("2026-12-27T00:00:00Z".into()),
			..Default::default()
		};
		let key = (
			877892,
			api.session.country_code_arc(),
			Listing::Playlist(id),
		);
		let put = |when| Snapshot {
			revision: None,
			resolved: false,
			summary: Some(Arc::new((when, playlist.clone()))),
			tracks: Arc::default(),
		};
		LISTS.insert(key.clone(), put(Instant::now())).await;
		assert!(api.playlist_for_read(&playlist.uuid).await.is_ok());
		assert!(api.get_playlist(&playlist.uuid).await.is_err());
		for other in [
			album_api(&server, "GB", 877892),
			album_api(&server, "US", 877893),
		] {
			assert!(other.playlist_for_read(&playlist.uuid).await.is_err());
		}
		LISTS
			.insert(key.clone(), put(Instant::now() - PLAYLIST_RECHECK))
			.await;
		assert!(api.playlist_for_read(&playlist.uuid).await.is_err());
		LISTS.insert(key.clone(), put(Instant::now())).await;
		api.update_playlist(&playlist.uuid, Some("Renamed"), None)
			.await
			.expect("edit");
		assert!(!LISTS.contains_key(&key));
	}

	#[tokio::test]
	async fn ranked_tracks_share_requests_without_mixing_sources_sizes_or_accounts() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
				let ids = if req.path.contains("/similarTracks?") {
					[91402, 91401]
				} else {
					assert!(req.path.contains("/relationships/tracks?"));
					[91401, 91402]
				};
				MockResponse::json(200, track_page(91404, &ids).to_string())
			}
		})
		.await;
		let api = album_api(&server, "US", 877897);
		let (first, second) = tokio::try_join!(
			api.artist_top_tracks_arc(91403, 2),
			api.artist_top_tracks_arc(91403, 2)
		)
		.expect("top tracks");
		assert!(Arc::ptr_eq(&first, &second));
		assert_eq!(first[0].id, 91401);
		let similar = api
			.track_recommendations_arc(91403, 2)
			.await
			.expect("similar");
		assert_eq!(similar[0].id, 91402);
		let repeat = api
			.track_recommendations_arc(91403, 2)
			.await
			.expect("repeat");
		assert!(Arc::ptr_eq(&similar, &repeat));
		assert_eq!(
			api.artist_top_tracks_arc(91403, 1)
				.await
				.expect("one")
				.len(),
			1
		);
		for other in [
			album_api(&server, "GB", 877897),
			album_api(&server, "US", 877899),
		] {
			let other = other
				.artist_top_tracks_arc(91403, 2)
				.await
				.expect("isolated");
			assert!(!Arc::ptr_eq(&first, &other));
		}
		assert_eq!(calls.load(Ordering::Relaxed), 5);
	}

	#[tokio::test]
	async fn album_tracks_coalesce_and_keep_disc_order_across_pages() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/albums/971010/relationships/items?"));
				assert!(req.path.contains("items.credits"));
				let mut page = if req.path.contains("page%5Bcursor%5D=disc2") {
					let mut page = track_page(971010, &[971013]);
					page["data"][0]["meta"]["volumeNumber"] = json!(2);
					page
				} else {
					assert!(!req.path.contains("cursor"));
					let mut page = track_page(971010, &[971014, 971012]);
					page["links"] = json!({"meta":{"nextCursor":"disc2"}});
					page
				};
				page["meta"] = json!({"total":3});
				MockResponse::json(200, page.to_string())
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
		assert_eq!(
			(a[2].track_number, a[2].volume_number, a[2].disc_number),
			(1, 2, Some(2))
		);
		assert_eq!(
			a[0].contributors
				.as_deref()
				.and_then(|all| all.first())
				.map(|c| c.role.as_str()),
			Some("Composer")
		);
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
				if !req.path.contains("cursor") {
					let mut page = track_page(971020, &[971021]);
					page["links"] = json!({"meta":{"nextCursor":"retry"}});
					page["meta"] = json!({"total":2});
					return MockResponse::json(200, page.to_string());
				}
				assert!(req.path.contains("page%5Bcursor%5D=retry"));
				match call {
					1 => MockResponse::json(200, r#"{"data":[]}"#),
					3 => MockResponse::json(404, "{}"),
					_ => MockResponse::json(200, track_page(971020, &[971022]).to_string()),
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
					1 => r#"{"data":[{}]}"#,
					_ => r#"{"data":[],"meta":{"total":0}}"#,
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
				if !req.path.contains("cursor") {
					let mut page = track_page(971050, &[971051]);
					page["links"] =
						json!({"next":"/albums/971050/relationships/items?page[cursor]=tail"});
					return MockResponse::json(200, page.to_string());
				}
				assert!(req.path.contains("page%5Bcursor%5D=tail"));
				let body = if call == 1 { "{}" } else { r#"{"data":[]}"# };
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
			async move { MockResponse::json(200, track_page(971060, &[971061]).to_string()) }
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
		let page = track_page(971070, &[971071, 971072, 971073]);
		let body = page.to_string();
		let server = MockServer::start(move |_: MockRequest| {
			let body = body.clone();
			async move { MockResponse::json(200, body) }
		})
		.await;
		let document: Document<Vec<Link>> = serde_json::from_value(page).expect("album fixture");
		let index = Index::new(&document.included);
		let loose = ["971071", "971072", "971073"].map(|id| {
			let mut track = index.track(id).expect("track");
			if id == "971072" {
				track.album.id = 0;
			}
			if id == "971073" {
				track.media_metadata = None;
			}
			track.into_cached_arc()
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
				let mut page = track_page(971030, &[971031]);
				page["included"][0]["attributes"]["title"] = json!(call.to_string());
				MockResponse::json(200, page.to_string())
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
