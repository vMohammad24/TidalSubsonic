use super::{CollectionPage, TRACK_CACHE, TidalApi, cache_ttl, clamp_weight, encode_path_segment};
use crate::error::TidalError;
use crate::models::{
	MixGains, Playlist, PlaylistDetail, SearchResultItems, Track, share_cached_arc,
};
use crate::session::{ApiVersion, PageKey};
use crate::stack_buf::{IntBuf, StackStr};
use moka::future::Cache;
use moka::ops::compute::Op;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;

const V1_PAGE_SIZE: u32 = 1_000;
const MAX_TRACK_PAGES: usize = 512;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;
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

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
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

	fn storable(self, playlist: &Playlist, account: i64) -> bool {
		self.count > super::OPENAPI_PAGE_SIZE as i32
			&& playlist
				.creator
				.as_ref()
				.is_some_and(|owner| owner.id == account)
	}
}

#[derive(Deserialize, Serialize)]
struct StoredPlaylist<T, C = Arc<str>> {
	id: u128,
	account: i64,
	country: C,
	revision: Revision,
	tracks: T,
}

enum PlaylistPage {
	Stored(StoredPlaylist<Vec<Arc<Track>>>),
	Fetched(Option<SearchResultItems<Arc<Track>>>),
}

impl StoredPlaylist<Vec<Arc<Track>>> {
	fn decode(body: &[u8], id: Uuid) -> Option<Self> {
		if body.len() > MAX_PLAYLIST_BYTES {
			return None;
		}
		let page: Self = serde_json::from_slice(body).ok()?;
		(page.id == id.as_u128()
			&& page.revision.count > super::OPENAPI_PAGE_SIZE as i32
			&& page.revision.count as usize == page.tracks.len()
			&& page.tracks.iter().all(|track| valid_track(track)))
		.then_some(page)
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

pub(super) fn valid_track(track: &Track) -> bool {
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
			let params = [
				("limit", limit_buf.format_u32(requested)),
				("offset", offset_buf.format_u32(next)),
			];
			let result = self
				.session
				.catalog_get::<CollectionPage<Track>>(ApiVersion::V1, path.as_str(), &params)
				.await;
			let (page, pending) = match result {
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
			if let Some(pending) = pending {
				pending.save().await;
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
				let tracks = match (&header, listing, revision) {
					(Some(header), Listing::Playlist(id), Some(revision))
						if !resolve_replacements
							&& revision.storable(&header.1, account)
							&& self.session.catalog_pages().is_some() =>
					{
						let page = self
							.playlist_page(&header.1.uuid, id, Some(revision.count))
							.await?;
						self.checked_owned_tracks(&header.1, id, revision, page)
							.await?
					}
					_ => fetch().await?,
				};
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
		let (album, tracks) = self.album_with_track_preview(album_id, |_| {}).await?;
		Ok((album, tracks?))
	}

	pub async fn album_with_track_preview(
		&self,
		album_id: i64,
		preview: impl Fn(Option<&[Arc<Track>]>),
	) -> Result<(Arc<super::Album>, Result<Tracks, Arc<TidalError>>), TidalError> {
		let bulk = self.track_metadata.is_some() && !super::ALBUM_CACHE.contains_key(&album_id);
		let tracks = self.ordered_tracks(Listing::Album(album_id), None, false, || {
			self.fetch_album_tracks(album_id, bulk, &preview)
		});
		tokio::try_join!(biased; self.album_details(album_id, bulk), async { Ok(tracks.await) })
	}

	pub async fn album_tracks_arc(&self, album_id: i64) -> Result<Tracks, Arc<TidalError>> {
		self.ordered_tracks(Listing::Album(album_id), None, false, || {
			self.fetch_album_tracks(album_id, false, |_| {})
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

	pub(super) async fn complete_mix_gains(
		&self,
		mix: &mut PlaylistDetail,
		wait: Duration,
	) -> bool {
		fn repair(gains: &mut MixGains, id: i64, (gain, peak): (Option<f64>, Option<f64>)) -> bool {
			if (gain, peak) == (Some(0.0), Some(0.0)) {
				return false;
			}
			let peak = peak.filter(|v| *v > 0.0);
			if gain.is_none() && peak.is_none() {
				return false;
			}
			let entry = gains.entry(id).or_default();
			entry.0 = entry.0.or(gain);
			entry.1 = entry.1.filter(|v| *v > 0.0).or(peak);
			entry.0.is_some() && entry.1.is_some()
		}

		let Some(account) = self.user_id() else {
			return false;
		};
		let country = self.session.country_code_arc();
		let Some(mut preload) = super::PRELOAD_CACHE.get(&(account, Arc::clone(&country))) else {
			return false;
		};
		let gains = &mut mix.track_gains;
		let mut missing: std::collections::HashSet<_> = mix
			.track_ids
			.iter()
			.filter_map(|id| id.parse::<i64>().ok())
			.filter(|id| {
				let gain = gains.get(id);
				if matches!(gain, Some((Some(_), Some(peak))) if *peak > 0.0) {
					return false;
				}
				let Some(track) = TRACK_CACHE.get(id) else {
					return true;
				};
				!repair(gains, *id, (track.replay_gain, track.peak))
			})
			.collect();
		if missing.is_empty() {
			return true;
		}
		if !wait.is_zero() {
			let _ = tokio::time::timeout(wait, preload.changed()).await;
		}
		let library = Arc::clone(&preload.borrow());
		missing.retain(|id| {
			!library
				.gains
				.get(id)
				.is_some_and(|&pair| repair(gains, *id, pair))
				&& !TRACK_CACHE
					.get(id)
					.is_some_and(|track| repair(gains, *id, (track.replay_gain, track.peak)))
		});
		let mut complete = library.complete;
		for &id in &library.playlists {
			if missing.is_empty() {
				break;
			}
			let key = (account, Arc::clone(&country), Listing::Playlist(id));
			let Some(list) = LISTS.get(&key).await else {
				complete = false;
				continue;
			};
			for track in list.tracks.iter() {
				if missing.contains(&track.id)
					&& repair(gains, track.id, (track.replay_gain, track.peak))
				{
					missing.remove(&track.id);
				}
			}
		}
		complete || missing.is_empty()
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

	async fn playlist_page(
		&self,
		playlist_id: &str,
		id: Uuid,
		expected: Option<i32>,
	) -> Result<PlaylistPage, TidalError> {
		if let Some((store, account, country)) = self.session.catalog_pages()
			&& let Some(body) = store.load(account, &country, PageKey::Playlist(id)).await
			&& let Some(page) = StoredPlaylist::decode(&body, id)
		{
			return Ok(PlaylistPage::Stored(page));
		}
		self.v1_ordered_tracks(
			TrackSource::Playlist(playlist_id),
			u32::MAX,
			0,
			expected,
			shared_track,
		)
		.await
		.map(PlaylistPage::Fetched)
	}

	async fn checked_owned_tracks(
		&self,
		playlist: &Playlist,
		id: Uuid,
		revision: Revision,
		page: PlaylistPage,
	) -> Result<Vec<Arc<Track>>, TidalError> {
		let storage = self
			.session
			.catalog_pages()
			.filter(|(_, account, _)| revision.storable(playlist, *account));
		let page = match page {
			PlaylistPage::Stored(saved)
				if saved.revision == revision
					&& storage.as_ref().is_some_and(|(_, account, country)| {
						saved.account == *account && saved.country == *country
					}) =>
			{
				return Ok(saved.tracks);
			}
			PlaylistPage::Stored(_) => {
				self.v1_ordered_tracks(
					TrackSource::Playlist(&playlist.uuid),
					u32::MAX,
					0,
					Some(revision.count),
					shared_track,
				)
				.await?
			}
			PlaylistPage::Fetched(page) => page,
		};
		if let (Some((store, account, country)), Some(page)) = (storage, &page)
			&& page.items.len() == revision.count as usize
			&& page
				.items
				.iter()
				.map(|track| track.estimated_bytes())
				.sum::<usize>()
				<= MAX_PLAYLIST_BYTES
			&& let Ok(body) = serde_json::to_vec(&StoredPlaylist {
				id: id.as_u128(),
				account,
				country: country.as_ref(),
				revision,
				tracks: &page.items,
			}) && body.len() <= MAX_PLAYLIST_BYTES
		{
			store
				.save(account, &country, PageKey::Playlist(id), &body)
				.await;
		}
		self.checked_playlist_tracks(playlist, page).await
	}

	async fn fetch_playlist_snapshot(
		&self,
		playlist_id: &str,
		id: Uuid,
	) -> Result<Snapshot, TidalError> {
		let checked = Instant::now();
		let (playlist, page) = tokio::try_join!(
			self.get_playlist(playlist_id),
			self.playlist_page(playlist_id, id, None)
		)?;
		let revision = Revision::of(&playlist);
		let tracks = if let Some(revision) = revision {
			Snapshot::shared(
				self.checked_owned_tracks(&playlist, id, revision, page)
					.await?,
			)
		} else {
			Arc::default()
		};
		Ok(Snapshot {
			revision,
			resolved: false,
			summary: Some(Arc::new((checked, playlist))),
			tracks,
		})
	}

	pub async fn playlist_for_read(&self, playlist_id: &str) -> Result<Playlist, TidalError> {
		let Some(key @ (_, _, Listing::Playlist(id))) = self.playlist_key(playlist_id) else {
			return self.get_playlist(playlist_id).await;
		};
		let entry = LISTS
			.entry_by_ref(&key)
			.or_try_insert_with(self.fetch_playlist_snapshot(playlist_id, id))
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
		if let Some(key @ (_, _, Listing::Playlist(id))) = self.playlist_key(playlist_id) {
			LISTS.invalidate(&key).await;
			if let Some((store, account, country)) = self.session.catalog_pages() {
				store
					.save(account, &country, PageKey::Playlist(id), &[])
					.await;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::api::openapi::{Document, Index, Link};
	use crate::api::relations::fixtures::{tracks as track_page, v1_tracks};
	use crate::session::CatalogPages;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use futures_util::future::BoxFuture;
	use serde_json::json;
	use std::sync::atomic::{AtomicUsize, Ordering};

	fn album_api(server: &MockServer, country: &str, user: i64) -> TidalApi {
		let mut api = browsing_api(server, country);
		Arc::get_mut(&mut api.session)
			.expect("unique session")
			.user_id = Some(user);
		api
	}

	#[derive(Default)]
	struct Pages(std::sync::Mutex<Vec<u8>>);

	#[tokio::test]
	async fn mixes_recover_real_gains_when_the_catalog_wins_the_preload_race() {
		use crate::api::{LibraryHints, PRELOAD_CACHE};

		let server = MockServer::start(|_: MockRequest| async move {
			panic!("mix gains must not fetch another playlist")
		})
		.await;
		let user = 7981662;
		let api = album_api(&server, "GB", user);
		let list = Uuid::new_v4();
		let key = (user, api.catalog_country());
		let (sender, gate) = tokio::sync::watch::channel(Arc::default());
		PRELOAD_CACHE.insert(key.clone(), gate);
		let mut mix: PlaylistDetail = serde_json::from_value(json!({
			"id":"test","name":"test","song_count":5,"duration_secs":1500,
			"track_ids":["9174551","9174552","9174553","9174554","9174555"]
		}))
		.expect("mix");
		mix.track_gains.insert(9174552, (None, Some(0.5)));
		mix.track_gains.insert(9174553, (Some(-3.0), Some(0.6)));
		mix.track_gains.insert(9174554, (Some(-4.0), None));
		TRACK_CACHE.insert(
			9174555,
			Arc::new(Track {
				id: 9174555,
				peak: Some(0.7),
				..Track::default()
			}),
		);
		tokio::select! {
			biased;
			_ = api.complete_mix_gains(&mut mix, Duration::ZERO) => {}
			_ = tokio::task::yield_now() => panic!("track batches already consumed the preload wait"),
		}
		let preload = async {
			tokio::task::yield_now().await;
			let tracks = [9174552, 9174553, 9174554].map(|id| {
				Arc::new(Track {
					id,
					replay_gain: Some(-1.5),
					peak: Some(0.8),
					..Track::default()
				})
			});
			LISTS
				.insert(
					(user, key.1.clone(), Listing::Playlist(list)),
					Snapshot {
						revision: None,
						summary: None,
						tracks: Arc::from(tracks),
						resolved: false,
					},
				)
				.await;
			let _ = sender.send(Arc::new(LibraryHints {
				complete: true,
				playlists: Box::new([list]),
				gains: MixGains::from([
					(9174551, (Some(-2.5), Some(0.9))),
					(9174555, (Some(-5.0), None)),
				]),
			}));
		};
		tokio::join!(
			api.complete_mix_gains(&mut mix, Duration::from_secs(1)),
			preload
		);
		assert_eq!(mix.track_gains.len(), 5);
		assert_eq!(mix.track_gains[&9174551], (Some(-2.5), Some(0.9)));
		assert_eq!(mix.track_gains[&9174552], (Some(-1.5), Some(0.5)));
		assert_eq!(mix.track_gains[&9174553], (Some(-3.0), Some(0.6)));
		assert_eq!(mix.track_gains[&9174554], (Some(-4.0), Some(0.8)));
		assert_eq!(mix.track_gains[&9174555], (Some(-5.0), Some(0.7)));
	}

	impl CatalogPages for Pages {
		fn load<'a>(
			&'a self,
			account: i64,
			country: &'a str,
			key: PageKey<'a>,
		) -> BoxFuture<'a, Option<bytes::Bytes>> {
			Box::pin(async move {
				if !matches!(key, PageKey::Playlist(_)) {
					return None;
				}
				assert_eq!((account, country), (877997, "GB"));
				let body = self.0.lock().expect("pages");
				(!body.is_empty()).then(|| body.clone().into())
			})
		}

		fn save<'a>(
			&'a self,
			account: i64,
			country: &'a str,
			key: PageKey<'a>,
			body: &'a [u8],
		) -> BoxFuture<'a, ()> {
			Box::pin(async move {
				if matches!(key, PageKey::Playlist(_)) {
					assert_eq!((account, country), (877997, "GB"));
					*self.0.lock().expect("pages") = body.to_vec();
				}
			})
		}
	}

	fn stored_api(server: &MockServer, pages: Arc<Pages>) -> TidalApi {
		let mut api = album_api(server, "GB", 877997);
		api.session = Arc::new(api.session.as_ref().clone().with_catalog_pages(pages));
		api
	}

	#[tokio::test]
	async fn fresh_owned_headers_reuse_ordered_tracks_without_bypassing_edits_or_replacements() {
		let id = Uuid::new_v4();
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let calls = Arc::clone(&observed);
			async move {
				let mut ids = (8818801..=8818821).collect::<Vec<_>>();
				ids[2] = ids[0];
				let doc = if req.path.contains("/tracks?") {
					calls.fetch_add(1, Ordering::SeqCst);
					v1_tracks(731, 0, 1000, 21, &ids)
				} else if req.path.contains("/relationships/items?") {
					assert!(req.path.contains("replaceMedia=items"));
					ids[1] = 900;
					track_page(731, &ids)
				} else {
					let playlist = json!({"type":"playlists","id":id.to_string(),"attributes":{
						"name":"List","lastModifiedAt":"2026-12-27T10:00:00Z","numberOfTrackItems":21
					},"relationships":{"owners":{"data":[{"type":"users","id":"877997"}]}}});
					if req.path.starts_with("/playlists?") {
						json!({"data":[playlist]})
					} else {
						json!({"data":playlist})
					}
				};
				MockResponse::json(200, doc.to_string())
			}
		})
		.await;
		let pages = Arc::new(Pages::default());
		let api = stored_api(&server, Arc::clone(&pages));
		let id = id.to_string();
		let key = api.playlist_key(&id).expect("playlist");
		let header = api.playlist_for_read(&id).await.expect("header");
		let original = api.playlist_tracks_arc(&header).await.expect("initial");
		assert_eq!(original.len(), 21);
		assert!(Arc::ptr_eq(&original[0], &original[2]));
		assert!(!pages.0.lock().expect("storage").is_empty());
		LISTS.invalidate(&key).await;
		let api = stored_api(&server, Arc::clone(&pages));
		let header = api.playlist_for_read(&id).await.expect("fresh header");
		let restored = api.playlist_tracks_arc(&header).await.expect("restored");
		assert_eq!(original, restored);
		LISTS.invalidate(&key).await;
		let listed = api.get_user_playlists(877997).await.expect("listing");
		let header = &listed.items[0];
		assert_eq!(
			original,
			api.playlist_tracks_arc(header).await.expect("listed")
		);
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		let resolved = api
			.resolved_playlist_tracks_arc(header)
			.await
			.expect("resolved");
		assert_eq!(resolved[1].id, 900);
		api.forget_playlist_tracks(&id).await;
		assert!(pages.0.lock().expect("storage").is_empty());
		api.playlist_for_read(&id)
			.await
			.expect("reloaded after edit");
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn playlist_replay_rejects_changed_unknown_corrupt_and_inaccessible_data() {
		let id = Uuid::new_v4();
		let mode = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&mode);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.load(Ordering::SeqCst);
			async move {
				let count = if n == 2 { 22 } else { 21 };
				if req.path.contains("/tracks?") {
					let ids = vec![9000 + n as i64; count];
					return MockResponse::json(
						200,
						v1_tracks(311, 0, 1000, count as u32, &ids).to_string(),
					);
				}
				if n == 6 {
					return MockResponse::json(403, "{}");
				}
				let modified = match n {
					0 => Some("2026-12-27T10:00:00Z"),
					4 => None,
					_ => Some("2026-12-27T10:00:00.001Z"),
				};
				let owner = if n == 5 { "123" } else { "877997" };
				let doc = json!({"data":{"type":"playlists","id":id.to_string(),"attributes":{
					"name":"List","lastModifiedAt":modified,"numberOfTrackItems":count
				},"relationships":{"owners":{"data":[{"type":"users","id":owner}]}}}});
				MockResponse::json(200, doc.to_string())
			}
		})
		.await;
		let pages = Arc::new(Pages::default());
		let api = stored_api(&server, Arc::clone(&pages));
		let id = id.to_string();
		let key = api.playlist_key(&id).expect("playlist");
		for n in 0..6 {
			mode.store(n, Ordering::SeqCst);
			LISTS.invalidate(&key).await;
			if n == 3 {
				*pages.0.lock().expect("storage") = b"{corrupt".to_vec();
			}
			let header = api.playlist_for_read(&id).await.expect("header");
			let tracks = api
				.playlist_tracks_arc(&header)
				.await
				.expect("fresh tracks");
			assert_eq!(tracks[0].id, 9000 + n as i64);
		}
		mode.store(6, Ordering::SeqCst);
		LISTS.invalidate(&key).await;
		assert!(matches!(
			api.playlist_for_read(&id).await,
			Err(TidalError::ApiError(403, _))
		));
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
	async fn cold_album_previews_ordered_tracks_before_the_header_and_only_once() {
		let id = 971140;
		let ready = Arc::new(tokio::sync::Notify::new());
		let gate = Arc::clone(&ready);
		let server = MockServer::start(move |req: MockRequest| {
			let gate = Arc::clone(&gate);
			async move {
				if req.path.contains("/tracks?") {
					let ids = (971141..=971161).rev().collect::<Vec<_>>();
					return MockResponse::json(200, v1_tracks(id, 0, 1000, 21, &ids).to_string());
				}
				assert!(req.path.contains("items.credits"));
				gate.notified().await;
				let mut doc: serde_json::Value =
					serde_json::from_str(&crate::api::openapi::tests::sample("albums", id))
						.expect("album");
				doc["data"]["attributes"]["numberOfTrackItems"] = json!(21);
				MockResponse::json(200, doc.to_string())
			}
		})
		.await;
		let mut api = album_api(&server, "US", id);
		api.track_metadata = Some(|_, _, _| {});
		let read = api.album_with_track_preview(id, |tracks| {
			let tracks = tracks.expect("valid bulk page");
			assert!(tracks.iter().map(|t| t.id).eq((971141..=971161).rev()));
			ready.notify_one();
		});
		let (album, tracks) = tokio::time::timeout(Duration::from_secs(2), read)
			.await
			.expect("preview overlaps header")
			.expect("album");
		assert_eq!(album.id, id);
		let tracks = tracks.expect("tracks");
		let (_, cached) = api
			.album_with_track_preview(id, |_| panic!("repeated preview"))
			.await
			.expect("cached album");
		assert!(Arc::ptr_eq(&tracks, &cached.expect("cached tracks")));
	}

	#[tokio::test]
	async fn missing_album_tracks_do_not_hide_a_valid_album_header() {
		let id = 971162;
		let server = MockServer::start(move |req: MockRequest| async move {
			if req.path.contains("/relationships/items?") {
				return MockResponse::json(404, "{}");
			}
			assert!(req.path.starts_with("/albums/971162?"));
			MockResponse::json(200, crate::api::openapi::tests::sample("albums", id))
		})
		.await;
		let api = album_api(&server, "US", id);
		let (album, tracks) = api
			.album_with_track_preview(id, |_| panic!("unexpected preview"))
			.await
			.expect("album header");
		assert_eq!(album.id, id);
		assert!(matches!(
			tracks.expect_err("missing tracks").as_ref(),
			TidalError::ResourceNotFound(..) | TidalError::ApiError(404, _)
		));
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
