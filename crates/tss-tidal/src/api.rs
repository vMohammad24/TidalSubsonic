mod album_tracks;
pub mod catalog;
mod genres;
mod miss_gate;
mod playlists;

pub use genres::GenrePage;

use self::miss_gate::MissKey;
use crate::stack_buf::{IntBuf, StackStr};
use crate::tidal::{
	error::TidalError,
	favorites::{
		CompactDate, add_favorite_str, get_favorites_count, remove_favorite,
		set_favorites_compact_map,
	},
	models::{
		Album, Artist, ArtistBio, Category, Lyrics, MixPlaylistInfo, Playlist, SearchResult,
		SearchResultItems, SharedSearchResult, Track, TrackContributor, entities::ArtworkAttrs,
	},
	session::{ApiVersion, Session},
};
use chrono::{SecondsFormat, Utc};
use moka::future::Cache;
use moka::sync::Cache as SyncCache;
use moka::{Equivalent, Expiry};
use reqwest::Method;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

pub const DEFAULT_CACHE_TTL_SECS: u64 = 3600;

const ALBUM_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const TRACK_CACHE_MAX_BYTES: u64 = 32 * 1024 * 1024;
const ARTIST_CACHE_MAX_BYTES: u64 = 8 * 1024 * 1024;
const SEARCH_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const ARTIST_BIO_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const USER_MIXES_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const LYRICS_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const TRACK_CONTRIBUTORS_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const CATEGORIES_CACHE_MAX_ENTRIES: u64 = 256;
const ARTIST_ALBUM_COUNT_CACHE_MAX_ENTRIES: u64 = 25_000;
const PRELOAD_CACHE_MAX_ENTRIES: u64 = 1_000;

static CONFIGURED_CACHE_TTL_SECS: AtomicU64 = AtomicU64::new(DEFAULT_CACHE_TTL_SECS);

pub fn set_cache_ttl(ttl: Duration) {
	CONFIGURED_CACHE_TTL_SECS.store(ttl.as_secs().max(1), Ordering::Relaxed);
}

pub fn cache_ttl() -> Duration {
	Duration::from_secs(CONFIGURED_CACHE_TTL_SECS.load(Ordering::Relaxed))
}

#[inline]
fn clamp_weight(bytes: usize) -> u32 {
	bytes.clamp(1, u32::MAX as usize) as u32
}

struct ConfigurableTtlExpiry {
	multiplier: u32,
}

impl<K, V> Expiry<K, V> for ConfigurableTtlExpiry {
	fn expire_after_create(&self, _key: &K, _value: &V, _created_at: Instant) -> Option<Duration> {
		Some(cache_ttl().saturating_mul(self.multiplier))
	}

	fn expire_after_update(
		&self,
		_key: &K,
		_value: &V,
		_updated_at: Instant,
		_duration_until_expiry: Option<Duration>,
	) -> Option<Duration> {
		Some(cache_ttl().saturating_mul(self.multiplier))
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SearchCacheKey {
	user_id: Option<i64>,
	country_code: Arc<str>,
	query: Box<str>,
	limit: u32,
	offset: u32,
}

impl SearchCacheKey {
	fn new(
		user_id: Option<i64>,
		country_code: Arc<str>,
		query: &str,
		limit: u32,
		offset: u32,
	) -> Self {
		Self {
			user_id,
			country_code,
			query: query.into(),
			limit,
			offset,
		}
	}

	fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>() + self.country_code.len() + self.query.len()
	}
}

#[derive(Hash)]
struct SearchCacheKeyRef<'a> {
	user_id: Option<i64>,
	country_code: &'a str,
	query: &'a str,
	limit: u32,
	offset: u32,
}

impl Equivalent<SearchCacheKey> for SearchCacheKeyRef<'_> {
	fn equivalent(&self, key: &SearchCacheKey) -> bool {
		self.user_id == key.user_id
			&& self.limit == key.limit
			&& self.offset == key.offset
			&& self.country_code == key.country_code.as_ref()
			&& self.query == key.query.as_ref()
	}
}

pub static ALBUM_CACHE: LazyLock<SyncCache<i64, Arc<Album>>> = LazyLock::new(|| {
	SyncCache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|_k, v: &Arc<Album>| clamp_weight(v.estimated_bytes()))
		.max_capacity(ALBUM_CACHE_MAX_BYTES)
		.build()
});
pub static TRACK_CACHE: LazyLock<SyncCache<i64, Arc<Track>>> = LazyLock::new(|| {
	SyncCache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|_k, v: &Arc<Track>| clamp_weight(v.estimated_bytes()))
		.max_capacity(TRACK_CACHE_MAX_BYTES)
		.build()
});
pub static ARTIST_CACHE: LazyLock<SyncCache<i64, Arc<Artist>>> = LazyLock::new(|| {
	SyncCache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|_k, v: &Arc<Artist>| clamp_weight(v.estimated_bytes()))
		.max_capacity(ARTIST_CACHE_MAX_BYTES)
		.build()
});
pub static SEARCH_CACHE: LazyLock<Cache<SearchCacheKey, Arc<SharedSearchResult>>> =
	LazyLock::new(|| {
		Cache::builder()
			.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
			.weigher(|k: &SearchCacheKey, v: &Arc<SharedSearchResult>| {
				clamp_weight(k.estimated_bytes() + v.estimated_bytes())
			})
			.max_capacity(SEARCH_CACHE_MAX_BYTES)
			.build()
	});

pub static ARTIST_ALBUM_COUNT_CACHE: LazyLock<SyncCache<i64, i32>> = LazyLock::new(|| {
	SyncCache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 2 })
		.max_capacity(ARTIST_ALBUM_COUNT_CACHE_MAX_ENTRIES)
		.build()
});

static PRELOAD_CACHE: LazyLock<SyncCache<i64, ()>> = LazyLock::new(|| {
	SyncCache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.max_capacity(PRELOAD_CACHE_MAX_ENTRIES)
		.build()
});

static ARTIST_BIO_CACHE: LazyLock<Cache<i64, Arc<ArtistBio>>> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|_k, v: &Arc<ArtistBio>| clamp_weight(v.estimated_bytes()))
		.max_capacity(ARTIST_BIO_CACHE_MAX_BYTES)
		.build()
});

type UserMixesCache = Cache<(i64, Arc<str>), Arc<[MixPlaylistInfo]>>;

static USER_MIXES_CACHE: LazyLock<UserMixesCache> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|key: &(i64, Arc<str>), v: &Arc<[MixPlaylistInfo]>| {
			let bytes = v
				.iter()
				.map(MixPlaylistInfo::estimated_bytes)
				.sum::<usize>();
			clamp_weight(size_of_val(key) + key.1.len() + bytes)
		})
		.max_capacity(USER_MIXES_CACHE_MAX_BYTES)
		.build()
});

type AlbumReviewCache = Cache<(Arc<str>, i64), Option<Arc<str>>>;

static ALBUM_REVIEW_CACHE: LazyLock<AlbumReviewCache> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|_, review: &Option<Arc<str>>| {
			clamp_weight(64 + review.as_deref().map_or(0, str::len))
		})
		.max_capacity(4 * 1024 * 1024)
		.build()
});

#[derive(Clone, Copy, Default)]
pub struct GenreTotals {
	pub songs: i32,
	pub albums: i32,
}

type GenreTotalsCache = Cache<(Option<i64>, Arc<str>, Box<str>, &'static str), i32>;

static GENRE_TOTALS: LazyLock<GenreTotalsCache> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.max_capacity(4096)
		.build()
});

static CATEGORIES_CACHE: LazyLock<Cache<Arc<str>, Arc<[Category]>>> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.max_capacity(CATEGORIES_CACHE_MAX_ENTRIES)
		.build()
});

static LYRICS_CACHE: LazyLock<Cache<i64, Arc<Lyrics>>> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.weigher(|_k, v: &Arc<Lyrics>| clamp_weight(v.estimated_bytes()))
		.max_capacity(LYRICS_CACHE_MAX_BYTES)
		.build()
});

static TRACK_CONTRIBUTORS_CACHE: LazyLock<Cache<i64, Arc<[TrackContributor]>>> =
	LazyLock::new(|| {
		Cache::builder()
			.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
			.weigher(|_k, v: &Arc<[TrackContributor]>| {
				let bytes = v
					.iter()
					.map(TrackContributor::estimated_bytes)
					.sum::<usize>();
				clamp_weight(bytes)
			})
			.max_capacity(TRACK_CONTRIBUTORS_CACHE_MAX_BYTES)
			.build()
	});

#[inline]
const fn is_unreserved_uri_byte(byte: u8) -> bool {
	byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
}

fn encode_path_segment(segment: &str) -> Result<Cow<'_, str>, TidalError> {
	if segment.bytes().any(|b| matches!(b, 0x00..=0x1F | 0x7F)) {
		return Err(TidalError::Unexpected("Invalid API path segment".into()));
	}

	let trimmed = segment.trim_matches(' ');
	if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
		return Err(TidalError::Unexpected("Invalid API path segment".into()));
	}

	let mut needs_encoding = false;
	for byte in trimmed.bytes() {
		if matches!(byte, b'/' | b'\\' | b'?' | b'#') {
			return Err(TidalError::Unexpected("Invalid API path segment".into()));
		}
		if !is_unreserved_uri_byte(byte) {
			needs_encoding = true;
		}
	}

	if !needs_encoding {
		return Ok(Cow::Borrowed(trimmed));
	}

	const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
	let mut encoded = String::with_capacity(trimmed.len() + 6);
	for byte in trimmed.bytes() {
		if is_unreserved_uri_byte(byte) {
			encoded.push(byte as char);
		} else {
			encoded.push('%');
			encoded.push(HEX_UPPER[(byte >> 4) as usize] as char);
			encoded.push(HEX_UPPER[(byte & 0x0F) as usize] as char);
		}
	}
	Ok(Cow::Owned(encoded))
}

fn best_artwork_url_owned(attrs: ArtworkAttrs) -> Option<String> {
	let mut files = attrs.files?;
	if files.is_empty() {
		return None;
	}
	let idx = files
		.iter()
		.position(|f| f.meta.width == 320 && f.meta.height == 320)
		.unwrap_or(0);
	Some(files.swap_remove(idx).href)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollectionPage<T> {
	items: Vec<T>,
	limit: Option<i32>,
	offset: Option<i32>,
	total_number_of_items: Option<i32>,
}

impl<T> From<CollectionPage<T>> for SearchResultItems<T> {
	fn from(page: CollectionPage<T>) -> Self {
		Self {
			items: page.items,
			limit: page.limit,
			offset: page.offset,
			total_number_of_items: page.total_number_of_items,
		}
	}
}

pub async fn collect_pages<T, F, Fut>(mut fetch: F) -> Result<Vec<T>, TidalError>
where
	F: FnMut(u32, u32) -> Fut,
	Fut: Future<Output = Result<SearchResultItems<T>, TidalError>>,
{
	const PAGE_SIZE: u32 = 500;
	let mut items = Vec::new();
	for _ in 0..512 {
		let offset = items.len() as u32;
		let page = fetch(PAGE_SIZE, offset).await?;
		if page.items.is_empty() {
			return Ok(items);
		}
		if page.offset.is_some_and(|start| start != offset as i32) {
			return Err(TidalError::Unexpected(
				"Inconsistent Tidal page offset".into(),
			));
		}
		let received = page.items.len();
		let limit = page
			.limit
			.filter(|&n| n > 0)
			.map_or(PAGE_SIZE, |n| n as u32);
		let total = page
			.total_number_of_items
			.and_then(|n| usize::try_from(n).ok());
		if offset == 0 {
			items = page.items;
			if let Some(total) = total {
				items.reserve(total.min(10_000).saturating_sub(items.len()));
			}
		} else {
			items.extend(page.items);
		}
		if total.map_or(received < limit as usize, |n| items.len() >= n) {
			return Ok(items);
		}
	}
	Err(TidalError::Unexpected("Too many Tidal pages".into()))
}

#[derive(Clone)]
pub struct TidalApi {
	session: Arc<Session>,
}

fn playlist_public(access_type: Option<&str>) -> Option<bool> {
	match access_type? {
		"PUBLIC" => Some(true),
		"PRIVATE" | "UNLISTED" => Some(false),
		_ => None,
	}
}

impl TidalApi {
	pub fn new(session: Arc<Session>, preload: bool) -> Self {
		let api = Self { session };

		if preload
			&& let Some(user_id) = api.user_id()
			&& get_favorites_count(user_id) == 0
		{
			api.preload();
		}
		api
	}

	pub fn configure_cache_ttl(ttl: Duration) {
		set_cache_ttl(ttl);
	}

	pub fn user_id(&self) -> Option<i64> {
		self.session.user_id
	}

	pub fn preload(&self) {
		if let Some(user_id) = self.user_id() {
			let Ok(handle) = tokio::runtime::Handle::try_current() else {
				tracing::debug!(user = %user_id, "Skipping preload without active Tokio runtime");
				return;
			};
			let mut should_start = false;
			PRELOAD_CACHE.get_with(user_id, || {
				should_start = true;
			});
			if !should_start {
				return;
			}
			tracing::info!(user = %user_id, "Preloading user");
			let genres = self.clone();
			handle.spawn(async move {
				if let Err(error) = genres.get_categories_arc().await {
					tracing::debug!(%error, "Failed to preload genres");
				}
			});

			let api = self.clone();
			handle.spawn(async move {
				let (albums_res, tracks_res, artists_res) = tokio::join!(
					collect_pages(|limit, offset| api.get_favorite_albums(user_id, limit, offset)),
					collect_pages(|limit, offset| api.get_favorite_tracks(user_id, limit, offset)),
					collect_pages(|limit, offset| api.get_favorite_artists(user_id, limit, offset)),
				);

				let cap = albums_res.as_ref().map_or(0, Vec::len)
					+ tracks_res.as_ref().map_or(0, Vec::len)
					+ artists_res.as_ref().map_or(0, Vec::len);
				let mut favorites: HashMap<i64, CompactDate> = HashMap::with_capacity(cap);
				let mut favorite_track_ids: Vec<i64> = Vec::with_capacity(5);
				let mut favorite_artist_ids: Vec<i64> = Vec::with_capacity(20);

				if let Ok(albums) = albums_res {
					for album in albums {
						let id = album.item.id;
						album.item.cache_owned();
						favorites.insert(id, CompactDate::from_string(album.created));
					}
				}

				if let Ok(tracks) = tracks_res {
					for track in tracks {
						let id = track.item.id;
						track.item.cache_owned();
						favorites.insert(id, CompactDate::from_string(track.created));
						if favorite_track_ids.len() < 5 {
							favorite_track_ids.push(id);
						}
					}
				}

				if let Ok(artists) = artists_res {
					for artist in artists {
						let id = artist.item.id;
						artist.item.cache_owned();
						favorites.insert(id, CompactDate::from_string(artist.created));
						if favorite_artist_ids.len() < 20 {
							favorite_artist_ids.push(id);
						}
					}
				}

				set_favorites_compact_map(user_id, favorites);

				match api.get_user_playlists(user_id).await {
					Ok(list) => {
						for pl in list.items {
							let playlist_id = pl.uuid;
							let mut offset: u32 = 0;
							let limit: u32 = 10000;

							loop {
								match api.get_playlist_tracks(&playlist_id, limit, offset).await {
									Ok(page) => {
										let count = page.items.len();
										for track in page.items {
											track.cache_owned();
										}

										if count < limit as usize {
											break;
										}
										offset += limit;
									}
									Err(e) => {
										tracing::error!(
											error = %e,
											playlist_id = %playlist_id,
											"Failed to fetch playlist tracks for preload"
										);
										break;
									}
								}
							}
						}
					}
					Err(e) => tracing::debug!(error = %e, "Failed to preload playlists"),
				}

				tokio::join!(
					async {
						for fav_track_id in &favorite_track_ids {
							if let Ok(recs) =
								api.get_track_recommendations(*fav_track_id, 20, 0).await
							{
								for rec in recs.items {
									rec.track.cache_owned();
								}
							}
						}
					},
					async {
						for fav_artist_id in &favorite_artist_ids {
							if let Ok(tracks) =
								api.get_artist_top_tracks(*fav_artist_id, 20, 0).await
							{
								for track in tracks.items {
									track.cache_owned();
								}
							}
						}
					},
				);
			});
		} else {
			tracing::debug!("No user id available for preload");
		}
	}

	async fn get_cached_entity_arc<T, F, Fut>(
		&self,
		cache_name: &'static str,
		cache: &SyncCache<i64, Arc<T>>,
		id: i64,
		shrink: fn(&mut T),
		fetch: F,
	) -> Result<Arc<T>, TidalError>
	where
		T: Send + Sync + 'static,
		F: FnOnce() -> Fut,
		Fut: std::future::Future<Output = Result<T, TidalError>>,
	{
		let mut gate = None;
		loop {
			if let Some(entity) = cache.get(&id) {
				self.session
					.observe_cache_access(cache_name, "hit", cache.entry_count());
				return Ok(entity);
			}
			if gate.is_some() {
				break;
			}
			gate = MissKey::Entity(cache_name, id).claim_or_wait().await;
		}
		self.session
			.observe_cache_access(cache_name, "miss", cache.entry_count());
		let mut entity = fetch().await?;
		shrink(&mut entity);
		let entity = Arc::new(entity);
		cache.insert(id, Arc::clone(&entity));
		self.session
			.observe_cache_access(cache_name, "insert", cache.entry_count());
		Ok(entity)
	}

	pub async fn get_album_arc(&self, album_id: i64) -> Result<Arc<Album>, TidalError> {
		self.get_cached_entity_arc(
			"album",
			&ALBUM_CACHE,
			album_id,
			Album::shrink_for_cache,
			|| async {
				let mut path = StackStr::<64>::new();
				path.push_str("/albums/");
				path.push_i64(album_id);
				self.session
					.request::<Album>(Method::GET, path.as_str(), None, None, ApiVersion::V1)
					.await
			},
		)
		.await
	}

	pub async fn get_album_review(&self, album_id: i64) -> Result<Option<Arc<str>>, TidalError> {
		let key = (self.session.country_code_arc(), album_id);
		if let Some(review) = ALBUM_REVIEW_CACHE.get(&key).await {
			return Ok(review);
		}
		#[derive(serde::Deserialize)]
		struct Review {
			text: Option<String>,
		}
		let mut path = StackStr::<64>::new();
		path.push_str("/albums/");
		path.push_i64(album_id);
		path.push_str("/review");
		let review = match self
			.session
			.request::<Review>(Method::GET, path.as_str(), None, None, ApiVersion::V1)
			.await
		{
			Ok(review) => review.text.filter(|s| !s.trim().is_empty()).map(Arc::from),
			Err(TidalError::ResourceNotFound(..)) => None,
			Err(error) => return Err(error),
		};
		ALBUM_REVIEW_CACHE.insert(key, review.clone()).await;
		Ok(review)
	}

	pub async fn get_album(&self, album_id: i64) -> Result<Album, TidalError> {
		self.get_album_arc(album_id)
			.await
			.map(|album| (*album).clone())
	}

	pub async fn get_track_arc(&self, track_id: i64) -> Result<Arc<Track>, TidalError> {
		self.get_cached_entity_arc(
			"track",
			&TRACK_CACHE,
			track_id,
			Track::shrink_for_cache,
			|| async {
				let mut path = StackStr::<64>::new();
				path.push_str("/tracks/");
				path.push_i64(track_id);
				self.session
					.request::<Track>(Method::GET, path.as_str(), None, None, ApiVersion::V1)
					.await
			},
		)
		.await
	}

	pub async fn get_track(&self, track_id: i64) -> Result<Track, TidalError> {
		self.get_track_arc(track_id)
			.await
			.map(|track| (*track).clone())
	}

	pub async fn get_track_recommendations(
		&self,
		track_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<
		crate::tidal::models::SearchResultItems<crate::tidal::models::entities::RecommendationItem>,
		TidalError,
	> {
		let mut path = StackStr::<64>::new();
		path.push_str("/tracks/");
		path.push_i64(track_id);
		path.push_str("/recommendations");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		let query = [
			("limit", limit_buf.format_u32(limit)),
			("offset", offset_buf.format_u32(offset)),
		];
		self.session
			.request::<crate::tidal::models::SearchResultItems<
				crate::tidal::models::entities::RecommendationItem,
			>>(
				Method::GET,
				path.as_str(),
				Some(&query),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_artist_arc(&self, artist_id: i64) -> Result<Arc<Artist>, TidalError> {
		self.get_cached_entity_arc(
			"artist",
			&ARTIST_CACHE,
			artist_id,
			Artist::shrink_for_cache,
			|| async {
				let mut path = StackStr::<64>::new();
				path.push_str("/artists/");
				path.push_i64(artist_id);
				self.session
					.request::<Artist>(Method::GET, path.as_str(), None, None, ApiVersion::V1)
					.await
			},
		)
		.await
	}

	pub async fn get_artist(&self, artist_id: i64) -> Result<Artist, TidalError> {
		self.get_artist_arc(artist_id)
			.await
			.map(|artist| (*artist).clone())
	}

	pub async fn get_artist_bio_arc(&self, artist_id: i64) -> Result<Arc<ArtistBio>, TidalError> {
		if let Some(bio) = ARTIST_BIO_CACHE.get(&artist_id).await {
			self.session
				.observe_cache_access("artist_bio", "hit", ARTIST_BIO_CACHE.entry_count());
			return Ok(bio);
		}
		self.session
			.observe_cache_access("artist_bio", "miss", ARTIST_BIO_CACHE.entry_count());

		let mut path = StackStr::<64>::new();
		path.push_str("/artists/");
		path.push_i64(artist_id);
		path.push_str("/bio");

		let bio = Arc::new(
			self.session
				.request::<ArtistBio>(Method::GET, path.as_str(), None, None, ApiVersion::V1)
				.await?,
		);
		ARTIST_BIO_CACHE.insert(artist_id, Arc::clone(&bio)).await;
		self.session
			.observe_cache_access("artist_bio", "insert", ARTIST_BIO_CACHE.entry_count());
		Ok(bio)
	}

	pub async fn get_artist_bio(&self, artist_id: i64) -> Result<ArtistBio, TidalError> {
		self.get_artist_bio_arc(artist_id)
			.await
			.map(|bio| (*bio).clone())
	}

	pub async fn get_lyrics_arc(&self, track_id: i64) -> Result<Arc<Lyrics>, TidalError> {
		if let Some(lyrics) = LYRICS_CACHE.get(&track_id).await {
			self.session
				.observe_cache_access("lyrics", "hit", LYRICS_CACHE.entry_count());
			return Ok(lyrics);
		}
		self.session
			.observe_cache_access("lyrics", "miss", LYRICS_CACHE.entry_count());

		let mut path = StackStr::<64>::new();
		path.push_str("/tracks/");
		path.push_i64(track_id);
		path.push_str("/lyrics");

		let lyrics = Arc::new(
			self.session
				.request::<Lyrics>(Method::GET, path.as_str(), None, None, ApiVersion::V1)
				.await?,
		);
		LYRICS_CACHE.insert(track_id, Arc::clone(&lyrics)).await;
		self.session
			.observe_cache_access("lyrics", "insert", LYRICS_CACHE.entry_count());
		Ok(lyrics)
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
		if let Some(contributors) = TRACK_CONTRIBUTORS_CACHE.get(&track_id).await {
			self.session.observe_cache_access(
				"track_contributors",
				"hit",
				TRACK_CONTRIBUTORS_CACHE.entry_count(),
			);
			return Ok(contributors);
		}
		self.session.observe_cache_access(
			"track_contributors",
			"miss",
			TRACK_CONTRIBUTORS_CACHE.entry_count(),
		);

		let mut path = StackStr::<64>::new();
		path.push_str("/tracks/");
		path.push_i64(track_id);
		path.push_str("/contributors");

		let res = self
			.session
			.request::<crate::tidal::models::SearchResultItems<TrackContributor>>(
				Method::GET,
				path.as_str(),
				None,
				None,
				ApiVersion::V1,
			)
			.await?;
		let contributors: Arc<[TrackContributor]> = Arc::from(res.items);
		TRACK_CONTRIBUTORS_CACHE
			.insert(track_id, Arc::clone(&contributors))
			.await;
		self.session.observe_cache_access(
			"track_contributors",
			"insert",
			TRACK_CONTRIBUTORS_CACHE.entry_count(),
		);
		Ok(contributors)
	}

	pub async fn get_track_contributors(
		&self,
		track_id: i64,
	) -> Result<Vec<TrackContributor>, TidalError> {
		self.get_track_contributors_arc(track_id)
			.await
			.map(|items| items.to_vec())
	}

	pub async fn get_playlist(&self, playlist_id: &str) -> Result<Playlist, TidalError> {
		let playlist_id = encode_path_segment(playlist_id)?;
		let mut path = StackStr::<96>::new();
		path.push_str("/playlists/");
		path.push_str(&playlist_id);
		self.session
			.request::<Playlist>(Method::GET, path.as_str(), None, None, ApiVersion::V1)
			.await
	}

	pub async fn get_user_mixes_arc(&self) -> Result<Arc<[MixPlaylistInfo]>, TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("No authenticated user for mix fetch".into())
		})?;
		let key = (user_id, self.session.country_code_arc());
		let mut gate = None;
		loop {
			if let Some(cached) = USER_MIXES_CACHE.get(&key).await {
				self.session.observe_cache_access(
					"user_mixes",
					"hit",
					USER_MIXES_CACHE.entry_count(),
				);
				return Ok(cached);
			}
			if gate.is_some() {
				break;
			}
			gate = MissKey::UserMixes(user_id, Arc::clone(&key.1))
				.claim_or_wait()
				.await;
		}

		self.session
			.observe_cache_access("user_mixes", "miss", USER_MIXES_CACHE.entry_count());

		let endpoints = [
			"/userDailyMixes/me",
			"/userDiscoveryMixes/me",
			"/userNewReleaseMixes/me",
			"/userOfflineMixes/me",
		];

		let (daily, discovery, new_release, offline) = tokio::join!(
			self.fetch_mix_endpoint(endpoints[0]),
			self.fetch_mix_endpoint(endpoints[1]),
			self.fetch_mix_endpoint(endpoints[2]),
			self.fetch_mix_endpoint(endpoints[3]),
		);

		let mut all_mixes: Vec<MixPlaylistInfo> = Vec::new();
		let mut any_succeeded = false;
		for (endpoint, result) in [
			(endpoints[0], daily),
			(endpoints[1], discovery),
			(endpoints[2], new_release),
			(endpoints[3], offline),
		] {
			match result {
				Ok(mixes) => {
					any_succeeded = true;
					all_mixes.extend(mixes);
					tracing::debug!(
						endpoint = %endpoint,
						found = %all_mixes.len(),
						"Fetched mix playlists"
					);
				}
				Err(e) => {
					tracing::warn!(endpoint = %endpoint, error = %e, "Failed to fetch mix endpoint");
				}
			}
		}

		let cached: Arc<[MixPlaylistInfo]> = Arc::from(all_mixes);
		if any_succeeded {
			USER_MIXES_CACHE.insert(key, Arc::clone(&cached)).await;
			self.session.observe_cache_access(
				"user_mixes",
				"insert",
				USER_MIXES_CACHE.entry_count(),
			);
		}

		Ok(cached)
	}

	pub async fn get_user_mixes(&self) -> Result<Vec<MixPlaylistInfo>, TidalError> {
		self.get_user_mixes_arc().await.map(|mixes| mixes.to_vec())
	}

	fn playlist_duration(value: &str) -> Option<i64> {
		let mut value = value.strip_prefix("PT")?;
		if value.is_empty() {
			return None;
		}
		let mut total = 0i64;
		for (unit, scale) in [('H', 3600), ('M', 60), ('S', 1)] {
			if let Some((raw, rest)) = value.split_once(unit) {
				let whole = if let Some((seconds, fraction)) = raw.split_once('.') {
					if unit != 'S'
						|| fraction.is_empty()
						|| !fraction.bytes().all(|b| b.is_ascii_digit())
					{
						return None;
					}
					seconds
				} else {
					raw
				};
				if !whole.bytes().all(|b| b.is_ascii_digit()) {
					return None;
				}
				let amount = whole.parse::<i64>().ok()?;
				total = total.checked_add(amount.checked_mul(scale)?)?;
				value = rest;
			}
		}
		value.is_empty().then_some(total)
	}

	pub fn get_image_url(&self, id: &str, width: u32, height: u32) -> String {
		const PREFIX: &str = "https://resources.tidal.com/images/";
		let mut w_buf = IntBuf::new();
		let mut h_buf = IntBuf::new();
		let w_str = w_buf.format_u32(width);
		let h_str = h_buf.format_u32(height);
		let mut out =
			String::with_capacity(PREFIX.len() + id.len() + 1 + w_str.len() + 1 + h_str.len() + 4);
		out.push_str(PREFIX);
		for part in id.split('-') {
			out.push_str(part);
			out.push('/');
		}
		out.push_str(w_str);
		out.push('x');
		out.push_str(h_str);
		out.push_str(".jpg");
		out
	}

	pub async fn search_shared(
		&self,
		query: &str,
		limit: u32,
		offset: u32,
	) -> Result<Arc<SharedSearchResult>, Arc<TidalError>> {
		let country_code = self.session.country_code_arc();
		let user_id = self.session.user_id;
		let lookup_key = SearchCacheKeyRef {
			user_id,
			country_code: country_code.as_ref(),
			query,
			limit,
			offset,
		};
		if let Some(cached) = SEARCH_CACHE.get(&lookup_key).await {
			self.session
				.observe_cache_access("search", "hit", SEARCH_CACHE.entry_count());
			return Ok(cached);
		}
		self.session
			.observe_cache_access("search", "miss", SEARCH_CACHE.entry_count());

		let key = SearchCacheKey::new(user_id, country_code, query, limit, offset);
		let entry = SEARCH_CACHE
			.entry(key)
			.or_try_insert_with(async {
				let mut limit_buf = IntBuf::new();
				let mut offset_buf = IntBuf::new();
				self.session
					.request::<SearchResult>(
						Method::GET,
						"/search",
						Some(&[
							("query", query),
							("limit", limit_buf.format_u32(limit)),
							("offset", offset_buf.format_u32(offset)),
						]),
						None,
						ApiVersion::V1,
					)
					.await
					.map(SearchResult::into_cached_arc)
			})
			.await?;
		if entry.is_fresh() {
			self.session
				.observe_cache_access("search", "insert", SEARCH_CACHE.entry_count());
		}
		Ok(entry.into_value())
	}

	pub async fn search_arc(
		&self,
		query: &str,
		limit: u32,
		offset: u32,
	) -> Result<Arc<SearchResult>, TidalError> {
		let page = self
			.search_shared(query, limit, offset)
			.await
			.map_err(TidalError::from_shared)?;
		Ok(page.owned_arc().await)
	}

	pub async fn search(
		&self,
		query: &str,
		limit: u32,
		offset: u32,
	) -> Result<SearchResult, TidalError> {
		self.search_shared(query, limit, offset)
			.await
			.map(|page| page.owned())
			.map_err(TidalError::from_shared)
	}

	pub async fn get_album_tracks(
		&self,
		album_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<crate::tidal::models::SearchResultItems<Track>, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/albums/");
		path.push_i64(album_id);
		path.push_str("/tracks");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<CollectionPage<Track>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
			.map(Into::into)
	}

	pub async fn get_artist_albums(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<crate::tidal::models::SearchResultItems<Album>, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/artists/");
		path.push_i64(artist_id);
		path.push_str("/albums");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<CollectionPage<Album>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
			.map(Into::into)
	}

	pub async fn get_artist_top_tracks(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<crate::tidal::models::SearchResultItems<Track>, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/artists/");
		path.push_i64(artist_id);
		path.push_str("/toptracks");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<crate::tidal::models::SearchResultItems<Track>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_similar_artists(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<crate::tidal::models::SearchResultItems<Artist>, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/artists/");
		path.push_i64(artist_id);
		path.push_str("/similar");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<crate::tidal::models::SearchResultItems<Artist>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_playlist_tracks(
		&self,
		playlist_id: &str,
		limit: u32,
		offset: u32,
	) -> Result<crate::tidal::models::SearchResultItems<Track>, TidalError> {
		let playlist_id = encode_path_segment(playlist_id)?;
		let mut path = StackStr::<96>::new();
		path.push_str("/playlists/");
		path.push_str(&playlist_id);
		path.push_str("/tracks");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<crate::tidal::models::SearchResultItems<Track>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_stream_url(
		&self,
		track_id: i64,
		quality: crate::tidal::models::Quality,
	) -> Result<crate::tidal::models::PlaybackInfo, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/tracks/");
		path.push_i64(track_id);
		path.push_str("/playbackinfopostpaywall");
		self.session
			.request::<crate::tidal::models::PlaybackInfo>(
				Method::GET,
				path.as_str(),
				Some(&[
					("audioquality", quality.as_api_str()),
					("playbackmode", "STREAM"),
					("assetpresentation", "FULL"),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_favorite_tracks(
		&self,
		user_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<
		crate::tidal::models::SearchResultItems<crate::tidal::models::FavoriteItem<Track>>,
		TidalError,
	> {
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/tracks");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<crate::tidal::models::SearchResultItems<crate::tidal::models::FavoriteItem<Track>>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_favorite_albums(
		&self,
		user_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<
		crate::tidal::models::SearchResultItems<crate::tidal::models::FavoriteItem<Album>>,
		TidalError,
	> {
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/albums");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<crate::tidal::models::SearchResultItems<crate::tidal::models::FavoriteItem<Album>>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_favorite_artists(
		&self,
		user_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<
		crate::tidal::models::SearchResultItems<crate::tidal::models::FavoriteItem<Artist>>,
		TidalError,
	> {
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/artists");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<crate::tidal::models::SearchResultItems<crate::tidal::models::FavoriteItem<Artist>>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_artist_singles(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<crate::tidal::models::SearchResultItems<Album>, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/artists/");
		path.push_i64(artist_id);
		path.push_str("/albums");
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request::<CollectionPage<Album>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
					("filter", "EPSANDSINGLES"),
				]),
				None,
				ApiVersion::V1,
			)
			.await
			.map(Into::into)
	}

	pub async fn add_favorite_track(&self, track_id: i64) -> Result<(), TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("User ID required for favorite operations".into())
		})?;
		let mut id_buf = IntBuf::new();
		let body = [("trackIds", id_buf.format_i64(track_id))];
		let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
		add_favorite_str(user_id, track_id, &now);
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/tracks");
		self.session
			.request_form_str::<()>(
				Method::POST,
				path.as_str(),
				None,
				Some(&body),
				ApiVersion::V1,
			)
			.await
	}

	pub async fn remove_favorite_track(&self, track_id: i64) -> Result<(), TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("User ID required for favorite operations".into())
		})?;
		remove_favorite(user_id, track_id);
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/tracks/");
		path.push_i64(track_id);
		self.session
			.request::<()>(Method::DELETE, path.as_str(), None, None, ApiVersion::V1)
			.await
	}

	pub async fn add_favorite_album(&self, album_id: i64) -> Result<(), TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("User ID required for favorite operations".into())
		})?;
		let mut id_buf = IntBuf::new();
		let body = [("albumIds", id_buf.format_i64(album_id))];
		let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
		add_favorite_str(user_id, album_id, &now);
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/albums");
		self.session
			.request_form_str::<()>(
				Method::POST,
				path.as_str(),
				None,
				Some(&body),
				ApiVersion::V1,
			)
			.await
	}

	pub async fn remove_favorite_album(&self, album_id: i64) -> Result<(), TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("User ID required for favorite operations".into())
		})?;
		remove_favorite(user_id, album_id);
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/albums/");
		path.push_i64(album_id);
		self.session
			.request::<()>(Method::DELETE, path.as_str(), None, None, ApiVersion::V1)
			.await
	}

	pub async fn add_favorite_artist(&self, artist_id: i64) -> Result<(), TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("User ID required for favorite operations".into())
		})?;
		let mut id_buf = IntBuf::new();
		let body = [("artistIds", id_buf.format_i64(artist_id))];
		let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
		add_favorite_str(user_id, artist_id, &now);
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/artists");
		self.session
			.request_form_str::<()>(
				Method::POST,
				path.as_str(),
				None,
				Some(&body),
				ApiVersion::V1,
			)
			.await
	}

	pub async fn remove_favorite_artist(&self, artist_id: i64) -> Result<(), TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("User ID required for favorite operations".into())
		})?;
		remove_favorite(user_id, artist_id);
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/artists/");
		path.push_i64(artist_id);
		self.session
			.request::<()>(Method::DELETE, path.as_str(), None, None, ApiVersion::V1)
			.await
	}

	pub async fn create_playlist(
		&self,
		title: &str,
		description: Option<&str>,
	) -> Result<Playlist, TidalError> {
		#[derive(serde::Serialize)]
		struct CreatePlaylistBody<'a> {
			data: CreatePlaylistData<'a>,
		}
		#[derive(serde::Serialize)]
		struct CreatePlaylistData<'a> {
			r#type: &'static str,
			attributes: CreatePlaylistAttributes<'a>,
		}
		#[derive(serde::Serialize)]
		#[serde(rename_all = "camelCase")]
		struct CreatePlaylistAttributes<'a> {
			name: &'a str,
			description: Option<&'a str>,
			access_type: &'static str,
		}

		let body = CreatePlaylistBody {
			data: CreatePlaylistData {
				r#type: "playlists",
				attributes: CreatePlaylistAttributes {
					name: title,
					description,
					access_type: "UNLISTED",
				},
			},
		};

		let response = self
			.session
			.request_json::<crate::tidal::models::JsonApiResponse<
				crate::tidal::models::PlaylistAttributesV2,
			>, _>(
				Method::POST,
				"/playlists",
				None,
				&body,
				ApiVersion::OpenApi,
			)
			.await?;

		let attrs = response.data.attributes;
		Ok(Playlist {
			uuid: response.data.id,
			title: attrs.name,
			description: attrs.description,
			created: attrs.created,
			last_updated: attrs.last_updated,
			playlist_type: attrs.playlist_type,
			public_playlist: playlist_public(attrs.access_type.as_deref()),
			..Default::default()
		})
	}

	pub async fn delete_playlist(&self, playlist_id: &str) -> Result<(), TidalError> {
		let mut trn = StackStr::<96>::new();
		trn.push_str("trn:playlist:");
		trn.push_str(playlist_id);
		self.session
			.request::<()>(
				Method::PUT,
				"/my-collection/playlists/folders/remove",
				Some(&[("trns", trn.as_str())]),
				None,
				ApiVersion::V2,
			)
			.await
	}

	pub async fn add_tracks_to_playlist<S: AsRef<str>>(
		&self,
		playlist_id: &str,
		track_ids: &[S],
	) -> Result<(), TidalError> {
		let playlist_id = encode_path_segment(playlist_id)?;
		let joined_cap: usize = track_ids
			.iter()
			.map(|id| id.as_ref().len())
			.sum::<usize>()
			.saturating_add(track_ids.len().saturating_sub(1));
		let mut joined = String::with_capacity(joined_cap);
		for (i, id) in track_ids.iter().enumerate() {
			if i > 0 {
				joined.push(',');
			}
			joined.push_str(id.as_ref());
		}
		let body = [
			("trackIds", joined.as_str()),
			("onArtifactNotFound", "FAIL"),
		];
		let mut path = StackStr::<96>::new();
		path.push_str("/playlists/");
		path.push_str(&playlist_id);
		path.push_str("/items");
		self.session
			.request_form_str::<()>(
				Method::POST,
				path.as_str(),
				None,
				Some(&body),
				ApiVersion::V1,
			)
			.await
	}

	pub async fn remove_tracks_from_playlist(
		&self,
		playlist_id: &str,
		index: u32,
	) -> Result<(), TidalError> {
		let playlist_id = encode_path_segment(playlist_id)?;
		let mut path = StackStr::<96>::new();
		path.push_str("/playlists/");
		path.push_str(&playlist_id);
		path.push_str("/items/");
		path.push_u32(index);
		self.session
			.request::<()>(Method::DELETE, path.as_str(), None, None, ApiVersion::V1)
			.await
	}

	pub async fn update_playlist(
		&self,
		playlist_id: &str,
		title: Option<&str>,
		description: Option<&str>,
	) -> Result<(), TidalError> {
		let playlist_id = encode_path_segment(playlist_id)?;
		let mut body: [(&str, &str); 2] = [("", ""); 2];
		let mut body_len = 0;
		if let Some(t) = title {
			body[body_len] = ("title", t);
			body_len += 1;
		}
		if let Some(desc) = description {
			body[body_len] = ("description", desc);
			body_len += 1;
		}

		let mut path = StackStr::<96>::new();
		path.push_str("/playlists/");
		path.push_str(&playlist_id);
		self.session
			.request_form_str::<()>(
				Method::POST,
				path.as_str(),
				None,
				Some(&body[..body_len]),
				ApiVersion::V1,
			)
			.await
	}

	pub async fn get_genre_totals(
		&self,
		category: &Category,
	) -> Result<GenreTotals, Arc<TidalError>> {
		let path = category.path.trim();
		let mut totals = GenreTotals::default();
		if category.has_tracks != Some(false) {
			totals.songs = self.genre_total::<Track>(path).await?;
		}
		if category.has_albums != Some(false) {
			totals.albums = self.genre_total::<Album>(path).await?;
		}
		Ok(totals)
	}

	async fn genre_total<T: genres::GenreItem>(&self, path: &str) -> Result<i32, Arc<TidalError>> {
		let key = (
			self.user_id(),
			self.session.country_code_arc(),
			path.into(),
			T::SUFFIX,
		);
		GENRE_TOTALS
			.try_get_with(key, async {
				match self.get_genre_items::<T>(path, 0, 0).await {
					Ok(page) => Ok(page.total_number_of_items.unwrap_or_default().max(0)),
					Err(TidalError::ResourceNotFound(..)) => Ok(0),
					Err(error) => Err(error),
				}
			})
			.await
	}

	pub async fn get_genre_tracks(
		&self,
		genre_id: &str,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Track>, TidalError> {
		self.get_genre_items(genre_id, limit, offset).await
	}

	pub async fn get_genre_albums(
		&self,
		genre_id: &str,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Album>, TidalError> {
		self.get_genre_items(genre_id, limit, offset).await
	}

	async fn get_genre_items<T: genres::GenreItem>(
		&self,
		genre_id: &str,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<T>, TidalError> {
		let mut path = StackStr::<96>::new();
		path.push_str("/genres/");
		path.push_str(&encode_path_segment(genre_id)?);
		path.push_str(T::SUFFIX);
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		let page = self
			.session
			.request::<CollectionPage<T>>(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await?;
		let received = page.items.len();
		if page.offset.is_some_and(|n| u32::try_from(n) != Ok(offset))
			|| received > limit as usize
			|| page.items.iter().any(|item| item.id() <= 0)
			|| page.total_number_of_items.is_some_and(|total| {
				total < 0
					|| (limit > 0 && received == 0 && offset < total as u32)
					|| (received > 0 && offset.saturating_add(received as u32) > total as u32)
			}) {
			return Err(TidalError::Unexpected("Invalid genre page".into()));
		}
		if limit > 0
			&& let Some(total) = page.total_number_of_items
		{
			let key = (
				self.user_id(),
				self.session.country_code_arc(),
				genre_id.into(),
				T::SUFFIX,
			);
			GENRE_TOTALS.insert(key, total).await;
		}
		Ok(page.into())
	}

	pub async fn get_categories_arc(&self) -> Result<Arc<[Category]>, TidalError> {
		let country_code = self.session.country_code_arc();
		let mut gate = None;
		loop {
			if let Some(cached) = CATEGORIES_CACHE.get(&country_code).await {
				self.session.observe_cache_access(
					"categories",
					"hit",
					CATEGORIES_CACHE.entry_count(),
				);
				return Ok(cached);
			}
			if gate.is_some() {
				break;
			}
			gate = MissKey::Categories(Arc::clone(&country_code))
				.claim_or_wait()
				.await;
		}
		self.session
			.observe_cache_access("categories", "miss", CATEGORIES_CACHE.entry_count());

		#[derive(serde::Deserialize)]
		#[serde(untagged)]
		enum Response {
			Array(Vec<Category>),
			Object { items: Vec<Category> },
		}

		let response = self
			.session
			.request::<Response>(Method::GET, "/genres", None, None, ApiVersion::V1)
			.await?;

		let items = match response {
			Response::Array(arr) => arr,
			Response::Object { items } => items,
		};
		let categories: Arc<[Category]> = Arc::from(items);
		CATEGORIES_CACHE
			.insert(country_code, Arc::clone(&categories))
			.await;
		self.session
			.observe_cache_access("categories", "insert", CATEGORIES_CACHE.entry_count());
		Ok(categories)
	}

	pub async fn get_categories(&self) -> Result<Vec<Category>, TidalError> {
		self.get_categories_arc()
			.await
			.map(|categories| categories.to_vec())
	}

	pub async fn send_event_batch(
		&self,
		events: &[crate::tidal::event_batch::PlaybackEvent],
	) -> Result<(), TidalError> {
		self.session.send_event_batch(events).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::observability::TidalObserver;
	use crate::tidal::config::TidalCredentials;
	use crate::tidal::session::SessionOptions;
	use crate::tidal::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::atomic::{AtomicUsize, Ordering};

	struct CacheObserver {
		name: &'static str,
		hits: AtomicUsize,
		misses: AtomicUsize,
		inserts: AtomicUsize,
	}

	impl CacheObserver {
		fn new(name: &'static str) -> Self {
			Self {
				name,
				hits: AtomicUsize::new(0),
				misses: AtomicUsize::new(0),
				inserts: AtomicUsize::new(0),
			}
		}
	}

	impl TidalObserver for CacheObserver {
		fn cache_access(&self, cache: &'static str, result: &'static str, _entries: u64) {
			if cache != self.name {
				return;
			}
			match result {
				"hit" => {
					self.hits.fetch_add(1, Ordering::SeqCst);
				}
				"miss" => {
					self.misses.fetch_add(1, Ordering::SeqCst);
				}
				"insert" => {
					self.inserts.fetch_add(1, Ordering::SeqCst);
				}
				_ => {}
			}
		}
	}

	#[test]
	fn test_parse_iso_duration_variations() {
		assert_eq!(TidalApi::playlist_duration("PT3M45S"), Some(225));
		assert_eq!(TidalApi::playlist_duration("PT1H20M30S"), Some(4830));
		assert_eq!(TidalApi::playlist_duration("PT45.123S"), Some(45));
		for value in ["PT", "PT+1S", "PT10.badS", "PT10.S", "PT1.1M", "PT10.1.2S"] {
			assert_eq!(TidalApi::playlist_duration(value), None, "{value}");
		}
		assert_eq!(TidalApi::playlist_duration("PT10M"), Some(600));
		assert_eq!(TidalApi::playlist_duration("PT9223372036854775807H"), None);
		assert_eq!(TidalApi::playlist_duration("invalid_string"), None);
	}

	static CACHE_TTL_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

	#[tokio::test]
	async fn test_configurable_cache_ttl() {
		let _lock = CACHE_TTL_TEST_LOCK.lock().await;
		let original = cache_ttl();
		TidalApi::configure_cache_ttl(Duration::from_secs(420));
		assert_eq!(cache_ttl(), Duration::from_secs(420));
		TidalApi::configure_cache_ttl(Duration::from_secs(0));
		assert_eq!(cache_ttl(), Duration::from_secs(1));
		TidalApi::configure_cache_ttl(original);
	}

	#[tokio::test]
	async fn search_coalesces_requests_and_shares_entities_without_retaining_owned_results() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_| {
			observed.fetch_add(1, Ordering::SeqCst);
			async {
				MockResponse::json(
					200,
					r#"{
					"artists":{"items":[{"id":71601,"name":"Artist"}]},
					"albums":{"items":[{"id":71602,"title":"Album"}]},
					"tracks":{"limit":4,"offset":5,"totalNumberOfItems":13,"items":[
						{"id":71603,"title":"First"},{"id":71604,"title":"Second"},
						{"id":71603,"title":"First"}
					]},
					"playlists":{"items":[{"uuid":"test-list","title":"List"}]},
					"videos":{"items":[{"id":71605,"title":"Video"}]}
				}"#,
				)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let query = uuid::Uuid::new_v4().to_string();
		let (first, second, owned) = tokio::join!(
			api.search_shared(&query, 4, 5),
			api.search_shared(&query, 4, 5),
			api.search_arc(&query, 4, 5)
		);
		let page = first.expect("shared result");
		let owned = owned.expect("owned result");
		assert_eq!(
			serde_json::to_value(&page).expect("shared JSON"),
			serde_json::to_value(&owned).expect("owned JSON")
		);
		assert!(Arc::ptr_eq(&page, &second.expect("concurrent result")));
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		let artist = &page.artists.as_ref().expect("artists").items[0];
		let album = &page.albums.as_ref().expect("albums").items[0];
		let track = &page.tracks.as_ref().expect("tracks").items[0];
		assert!(Arc::ptr_eq(
			artist,
			&ARTIST_CACHE.get(&71601).expect("artist")
		));
		assert!(Arc::ptr_eq(album, &ALBUM_CACHE.get(&71602).expect("album")));
		assert!(Arc::ptr_eq(track, &TRACK_CACHE.get(&71603).expect("track")));
		assert!(
			page.estimated_bytes()
				>= size_of::<SharedSearchResult>()
					+ artist.estimated_bytes()
					+ album.estimated_bytes()
					+ track.estimated_bytes()
		);
		let tracks = owned.tracks.as_ref().expect("owned tracks");
		assert_eq!(tracks.limit, Some(4));
		assert_eq!(tracks.offset, Some(5));
		assert_eq!(tracks.total_number_of_items, Some(13));
		assert_eq!(
			tracks.items.iter().map(|t| t.id).collect::<Vec<_>>(),
			[71603, 71604, 71603]
		);
		assert_eq!(
			owned.playlists.as_ref().expect("lists").items[0].uuid,
			"test-list"
		);
		assert_eq!(owned.videos.as_ref().expect("videos").items[0].id, 71605);
		let weak = Arc::downgrade(&owned);
		drop(owned);
		assert!(weak.upgrade().is_none());
		let mut other = browsing_api(&server, "US");
		Arc::get_mut(&mut other.session)
			.expect("unique session")
			.user_id = Some(71606);
		other.search_shared(&query, 4, 5).await.expect("other user");
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn concurrent_search_errors_preserve_retry_after_and_allow_retry() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_| {
			let first = observed.fetch_add(1, Ordering::SeqCst) == 0;
			async move {
				if first {
					MockResponse::json(429, "").with_header("Retry-After", "3600")
				} else {
					MockResponse::json(200, "{}")
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let query = uuid::Uuid::new_v4().to_string();
		let (a, b) = tokio::join!(api.search(&query, 1, 0), api.search_arc(&query, 1, 0));
		assert!(matches!(a, Err(TidalError::RateLimitAfter(3600))));
		assert!(matches!(b, Err(TidalError::RateLimitAfter(3600))));
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		api.search_shared(&query, 1, 0).await.expect("fresh page");
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn test_search_cache_hits_and_keys_by_country_query_limit_offset() {
		let _lock = CACHE_TTL_TEST_LOCK.lock().await;
		let upstream_calls = Arc::new(AtomicUsize::new(0));
		let upstream_calls_srv = Arc::clone(&upstream_calls);

		let server = MockServer::start(move |_req: MockRequest| {
			let calls = Arc::clone(&upstream_calls_srv);
			async move {
				let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
				MockResponse::json(
					200,
					format!(
						r#"{{"artists":{{"limit":10,"offset":0,"totalNumberOfItems":1,"items":[{{"id":{n},"name":"Artist {n}"}}]}}}}"#
					),
				)
			}
		})
		.await;

		let observer = Arc::new(CacheObserver::new("search"));
		let creds = TidalCredentials::new("api-tok", "cid", "csec");

		let session_us = Arc::new(
			Session::new(
				SessionOptions {
					country_code: Some("US".to_string()),
					access_token: Some("tok".to_string()),
					credentials: Some(creds.clone()),
					..Default::default()
				},
				None,
			)
			.with_observer(Arc::clone(&observer) as Arc<dyn TidalObserver>)
			.with_test_endpoints(server.base_url.clone(), server.base_url.clone()),
		);
		let api_us = TidalApi::new(session_us, false);

		let unique_query = format!("daft punk {}", uuid::Uuid::new_v4());

		let first = api_us
			.search(&unique_query, 10, 0)
			.await
			.expect("first search");
		let second = api_us
			.search(&unique_query, 10, 0)
			.await
			.expect("cached search");
		assert_eq!(upstream_calls.load(Ordering::SeqCst), 1);
		assert_eq!(
			first.artists.as_ref().unwrap().items[0].id,
			second.artists.as_ref().unwrap().items[0].id
		);
		assert_eq!(observer.misses.load(Ordering::SeqCst), 1);
		assert_eq!(observer.inserts.load(Ordering::SeqCst), 1);
		assert_eq!(observer.hits.load(Ordering::SeqCst), 1);

		let _ = api_us
			.search(&unique_query, 20, 0)
			.await
			.expect("different limit");
		assert_eq!(upstream_calls.load(Ordering::SeqCst), 2);

		let _ = api_us
			.search(&unique_query, 10, 5)
			.await
			.expect("different offset");
		assert_eq!(upstream_calls.load(Ordering::SeqCst), 3);

		let session_gb = Arc::new(
			Session::new(
				SessionOptions {
					country_code: Some("GB".to_string()),
					access_token: Some("tok".to_string()),
					credentials: Some(creds),
					..Default::default()
				},
				None,
			)
			.with_observer(Arc::clone(&observer) as Arc<dyn TidalObserver>)
			.with_test_endpoints(server.base_url.clone(), server.base_url.clone()),
		);
		let api_gb = TidalApi::new(session_gb, false);

		let gb_first = api_gb
			.search(&unique_query, 10, 0)
			.await
			.expect("GB search");
		let gb_second = api_gb
			.search(&unique_query, 10, 0)
			.await
			.expect("GB cached search");
		assert_eq!(upstream_calls.load(Ordering::SeqCst), 4);
		assert_eq!(
			gb_first.artists.as_ref().unwrap().items[0].id,
			gb_second.artists.as_ref().unwrap().items[0].id
		);
		assert_eq!(observer.hits.load(Ordering::SeqCst), 2);
	}

	#[test]
	fn test_encode_path_segment_encodes_and_rejects_traversal() {
		let pop = encode_path_segment("Pop").unwrap();
		assert!(matches!(pop, Cow::Borrowed("Pop")));
		let indie = encode_path_segment("  indie-rock  ").unwrap();
		assert!(matches!(indie, Cow::Borrowed("indie-rock")));
		let uuid_seg = encode_path_segment("550e8400-e29b-41d4-a716-446655440000").unwrap();
		assert!(matches!(
			uuid_seg,
			Cow::Borrowed("550e8400-e29b-41d4-a716-446655440000")
		));
		let rnb = encode_path_segment("R&B").unwrap();
		assert!(matches!(rnb, Cow::Owned(_)));
		assert_eq!(rnb, "R%26B");
		assert_eq!(encode_path_segment("Hip Hop").unwrap(), "Hip%20Hop");

		for bad in [
			"",
			"   ",
			".",
			"..",
			"../users/me",
			"indie/rock",
			"pop\\tracks",
			"pop?limit=1",
			"pop#frag",
			"pop\r\n",
		] {
			assert!(
				encode_path_segment(bad).is_err(),
				"expected path segment rejection for {bad:?}"
			);
		}
	}

	#[test]
	fn test_get_image_url_formats_without_intermediate_replace() {
		let session = Arc::new(Session::new(SessionOptions::default(), None));
		let api = TidalApi::new(session, false);
		assert_eq!(
			api.get_image_url("8d3e2329-873b-4c07-b353-0b0c5cbbf3b8", 750, 750),
			"https://resources.tidal.com/images/8d3e2329/873b/4c07/b353/0b0c5cbbf3b8/750x750.jpg"
		);
		assert_eq!(
			api.get_image_url("single", 160, 160),
			"https://resources.tidal.com/images/single/160x160.jpg"
		);
		assert_eq!(
			api.get_image_url("", 320, 320),
			"https://resources.tidal.com/images//320x320.jpg"
		);
	}

	#[test]
	fn test_search_cache_key_equivalent_and_hash_match() {
		use std::collections::hash_map::DefaultHasher;
		use std::hash::{Hash, Hasher};

		let owned = SearchCacheKey::new(Some(9), "US".into(), "daft punk", 25, 50);
		let borrowed = SearchCacheKeyRef {
			user_id: Some(9),
			country_code: "US",
			query: "daft punk",
			limit: 25,
			offset: 50,
		};
		assert!(borrowed.equivalent(&owned));
		assert!(
			!SearchCacheKeyRef {
				user_id: Some(10),
				..borrowed
			}
			.equivalent(&owned)
		);

		let mut h1 = DefaultHasher::new();
		owned.hash(&mut h1);
		let mut h2 = DefaultHasher::new();
		borrowed.hash(&mut h2);
		assert_eq!(h1.finish(), h2.finish());
	}

	#[tokio::test]
	async fn collection_pages_follow_actual_offsets_and_server_limits() {
		for total in [Some(7), None] {
			let mut offsets = Vec::new();
			let result = collect_pages(|_, offset| {
				offsets.push(offset);
				async move {
					Ok(SearchResultItems {
						items: (offset..(offset + 3).min(7)).collect(),
						offset: Some(offset as i32),
						limit: Some(3),
						total_number_of_items: total,
					})
				}
			})
			.await
			.expect("collection");
			assert_eq!(result, [0, 1, 2, 3, 4, 5, 6]);
			assert_eq!(offsets, [0, 3, 6]);
		}
		let repeated = collect_pages(|_, _| async {
			Ok(SearchResultItems {
				items: vec![7],
				offset: Some(0),
				limit: Some(1),
				total_number_of_items: Some(2),
			})
		})
		.await;
		assert!(matches!(repeated, Err(TidalError::Unexpected(_))));
	}

	pub(super) fn browsing_api(server: &MockServer, country: &str) -> TidalApi {
		let session = Session::new(
			SessionOptions {
				country_code: Some(country.to_owned()),
				access_token: Some("tok".into()),
				credentials: Some(TidalCredentials::new("api-tok", "cid", "csec")),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone());
		TidalApi::new(Arc::new(session), false)
	}

	#[tokio::test]
	async fn artist_release_pages_require_items_and_only_count_merged_results() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.contains("filter=EPSANDSINGLES") {
				MockResponse::json(200, r#"{"totalNumberOfItems":4}"#)
			} else {
				MockResponse::json(200, r#"{"totalNumberOfItems":7,"items":[{"id":981040}]}"#)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let page = api
			.get_artist_albums(981041, 1, 0)
			.await
			.expect("partial page");
		assert_eq!(page.items.len(), 1);
		assert_eq!(page.total_number_of_items, Some(7));
		assert!(!ARTIST_ALBUM_COUNT_CACHE.contains_key(&981041));
		assert!(api.get_artist_singles(981041, 1, 0).await.is_err());
	}

	#[tokio::test]
	async fn genre_totals_coalesce_per_country_and_use_metadata_only_requests() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if req.path.starts_with("/genres/R%26B/albums?") && req.path.contains("limit=3") {
					return MockResponse::json(
						200,
						r#"{"totalNumberOfItems":8,"items":[{"id":37}]}"#,
					);
				}
				assert!(req.path.contains("limit=0"), "{}", req.path);
				assert!(req.path.contains("offset=0"));
				let total = if req.path.starts_with("/genres/R%26B/tracks?") {
					270
				} else {
					283
				};
				MockResponse::json(
					200,
					format!(r#"{{"totalNumberOfItems":{total},"items":[]}}"#),
				)
			}
		})
		.await;
		let api = browsing_api(&server, "COUNTS_TEST_A");
		let genre = Category {
			path: "R&B".into(),
			has_albums: Some(true),
			has_tracks: Some(true),
			..Default::default()
		};
		let (a, b) = tokio::join!(api.get_genre_totals(&genre), api.get_genre_totals(&genre));
		let (a, b) = (a.expect("first lookup"), b.expect("coalesced lookup"));
		assert_eq!((a.songs, b.albums), (270, 283));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
		let other = browsing_api(&server, "COUNTS_TEST_B");
		let albums = other.get_genre_albums("R&B", 3, 0).await.expect("albums");
		assert_eq!(albums.items[0].id, 37);
		let albums_only = Category {
			has_tracks: Some(false),
			..genre
		};
		let counts = other
			.get_genre_totals(&albums_only)
			.await
			.expect("stored album count");
		assert_eq!((counts.songs, counts.albums), (0, 8));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn album_reviews_cache_both_found_and_missing_text() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if req.path.starts_with("/albums/18/review?") {
					MockResponse::json(200, r#"{"text":"Review.","summary":"Summary."}"#)
				} else {
					MockResponse::json(404, "{}")
				}
			}
		})
		.await;
		let api = browsing_api(&server, "REVIEWS_TEST");
		for _ in 0..2 {
			assert_eq!(
				api.get_album_review(18).await.expect("review").as_deref(),
				Some("Review.")
			);
			assert!(
				api.get_album_review(19)
					.await
					.expect("missing review")
					.is_none()
			);
		}
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn test_categories_cache_hits_per_country_code() {
		let calls = Arc::new(AtomicUsize::new(0));
		let calls_srv = Arc::clone(&calls);

		let server = MockServer::start(move |req: MockRequest| {
			let calls = Arc::clone(&calls_srv);
			async move {
				let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
				let country = if req.path.contains("countryCode=C1") {
					"C1"
				} else {
					"C2"
				};
				MockResponse::json(
					200,
					format!(r#"[{{"id":"g-{n}","name":"Genre {country}","path":"{country}"}}]"#),
				)
			}
		})
		.await;

		let creds = TidalCredentials::new("api-tok", "cid", "csec");
		let observer = Arc::new(CacheObserver::new("categories"));
		let make_api = |cc: &str| {
			let session = Arc::new(
				Session::new(
					SessionOptions {
						country_code: Some(cc.to_string()),
						access_token: Some("tok".to_string()),
						credentials: Some(creds.clone()),
						..Default::default()
					},
					None,
				)
				.with_observer(observer.clone())
				.with_test_endpoints(server.base_url.clone(), server.base_url.clone()),
			);
			TidalApi::new(session, false)
		};

		let cc1 = format!("C1_{}", uuid::Uuid::new_v4());
		let cc2 = format!("C2_{}", uuid::Uuid::new_v4());
		let api1 = make_api(&cc1);
		let api2 = make_api(&cc2);

		let (first, second) = tokio::join!(api1.get_categories_arc(), api1.get_categories_arc());
		let (first, second) = (
			first.expect("first categories"),
			second.expect("shared categories"),
		);
		assert!(Arc::ptr_eq(&first, &second));
		assert_eq!(calls.load(Ordering::SeqCst), 1);

		let other_first = api2.get_categories_arc().await.expect("cc2 categories");
		let other_second = api2.get_categories_arc().await.expect("cc2 cached");
		assert!(Arc::ptr_eq(&other_first, &other_second));
		assert!(!Arc::ptr_eq(&first, &other_first));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
		assert_eq!(observer.misses.load(Ordering::SeqCst), 2);
		assert_eq!(observer.inserts.load(Ordering::SeqCst), 2);
		assert_eq!(observer.hits.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn test_typed_arc_caches_for_bio_lyrics_contributors_and_mixes() {
		let calls = Arc::new(AtomicUsize::new(0));
		let calls_srv = Arc::clone(&calls);

		let server = MockServer::start(move |req: MockRequest| {
			let calls = Arc::clone(&calls_srv);
			async move {
				calls.fetch_add(1, Ordering::SeqCst);
				if req.path.starts_with("/artists/") && req.path.contains("/bio") {
					MockResponse::json(200, r#"{"text":"Bio body","source":"TiVo"}"#)
				} else if req.path.starts_with("/tracks/") && req.path.contains("/lyrics") {
					MockResponse::json(
						200,
						r#"{"trackId":777001,"lyrics":"Hello","subtitles":"[00:01.00] Hello"}"#,
					)
				} else if req.path.starts_with("/tracks/") && req.path.contains("/contributors") {
					MockResponse::json(
						200,
						r#"{"items":[{"name":"Producer A","role":"Producer"}]}"#,
					)
				} else if req.path.starts_with("/userDailyMixes/me") {
					MockResponse::json(
						200,
						r#"{"included":[{"type":"playlists","id":"m-daily","attributes":{
							"name":"Daily","duration":"PT1H2M3S","numberOfItems":15,
							"accessType":"PRIVATE","createdAt":"2026-01-01T00:00:00Z",
							"lastModifiedAt":"2026-01-02T00:00:00Z"}}]}"#,
					)
				} else if req.path.starts_with("/playlists/m-daily") {
					MockResponse::json(
						200,
						r#"{"data":{"type":"playlists","id":"m-daily",
						"attributes":{"name":"Daily","accessType":"PRIVATE",
						"createdAt":"2026-01-01T00:00:00Z","lastModifiedAt":"2026-01-02T00:00:00Z",
						"duration":"PT1H2M3S","numberOfItems":15},
						"relationships":{"items":{"data":[{"type":"tracks","id":"31"}]}}}}"#,
					)
				} else if req.path.starts_with("/userDiscoveryMixes/me") {
					MockResponse::json(
						200,
						r#"{"included":[{"type":"playlists","id":"m-disc","attributes":{"name":"Discovery"}}]}"#,
					)
				} else if req.path.starts_with("/userNewReleaseMixes/me") {
					MockResponse::json(200, r#"{"included":[]}"#)
				} else if req.path.starts_with("/userOfflineMixes/me") {
					MockResponse::json(
						200,
						r#"{"included":[{"type":"playlists","id":"m-off","attributes":{"name":"Offline"}}]}"#,
					)
				} else {
					MockResponse::json(404, r#"{"error":"not_found"}"#)
				}
			}
		})
		.await;

		let creds = TidalCredentials::new("api-tok", "cid", "csec");
		let mut session = Session::new(
			SessionOptions {
				country_code: Some("US".to_string()),
				access_token: Some("tok".to_string()),
				credentials: Some(creds),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone());
		session.user_id = Some(888_001);
		let api = TidalApi::new(Arc::new(session), false);

		let bio1 = api.get_artist_bio_arc(888_101).await.expect("bio1");
		let bio2 = api.get_artist_bio_arc(888_101).await.expect("bio2");
		assert!(Arc::ptr_eq(&bio1, &bio2));
		assert_eq!(bio1.text, "Bio body");

		let lyr1 = api.get_lyrics_arc(888_201).await.expect("lyr1");
		let lyr2 = api.get_lyrics_arc(888_201).await.expect("lyr2");
		assert!(Arc::ptr_eq(&lyr1, &lyr2));
		assert_eq!(lyr1.lyrics, "Hello");

		let con1 = api.get_track_contributors_arc(888_201).await.expect("con1");
		let con2 = api.get_track_contributors_arc(888_201).await.expect("con2");
		assert!(Arc::ptr_eq(&con1, &con2));
		assert_eq!(con1.len(), 1);

		let mix1 = api.get_user_mixes_arc().await.expect("mix1");
		let mix2 = api.get_user_mixes_arc().await.expect("mix2");
		assert!(Arc::ptr_eq(&mix1, &mix2));
		let ids: Vec<&str> = mix1.iter().map(|m| m.id.as_str()).collect();
		assert_eq!(ids, vec!["m-daily", "m-disc", "m-off"]);

		assert_eq!(calls.load(Ordering::SeqCst), 7);
		let mix = &mix1[0];
		assert_eq!(mix.song_count, 15);
		assert_eq!(mix.duration_secs, 3723);
		assert_eq!(mix.created.as_deref(), Some("2026-01-01T00:00:00Z"));
		assert_eq!(mix.last_updated.as_deref(), Some("2026-01-02T00:00:00Z"));
		assert_eq!(mix.public_playlist, Some(false));
		let detail = api
			.get_openapi_playlist_detail(&mix.id)
			.await
			.expect("mix detail");
		assert_eq!(detail.created, mix.created);
		assert_eq!(detail.last_updated, mix.last_updated);
		assert_eq!(detail.duration_secs, mix.duration_secs);
		assert_eq!(detail.public_playlist, mix.public_playlist);
	}

	#[tokio::test]
	async fn mix_requests_retry_failures_and_coalesce_per_user_and_market() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if call < 4 || !req.path.starts_with("/userDailyMixes/me") {
					return MockResponse::json(404, "{}");
				}
				MockResponse::json(
					200,
					r#"{"included":[{"type":"playlists","id":"daily","attributes":{"name":"Daily"}}]}"#,
				)
			}
		})
		.await;
		let client = |user, country: &str| {
			let mut api = browsing_api(&server, country);
			Arc::get_mut(&mut api.session)
				.expect("unique session")
				.user_id = Some(user);
			api
		};
		let api = client(888_002, "US");
		assert!(api.get_user_mixes_arc().await.expect("fallback").is_empty());
		assert_eq!(calls.load(Ordering::SeqCst), 4);
		let peer = client(888_002, "US");
		let (a, b) = tokio::try_join!(api.get_user_mixes_arc(), peer.get_user_mixes_arc())
			.expect("shared partial result");
		assert_eq!(a.len(), 1);
		assert_eq!(a[0].id, "daily");
		assert!(Arc::ptr_eq(&a, &b));
		assert_eq!(calls.load(Ordering::SeqCst), 8);
		for other in [client(888_002, "GB"), client(888_003, "US")] {
			let mixes = other.get_user_mixes_arc().await.expect("distinct mixes");
			assert!(!Arc::ptr_eq(&a, &mixes));
		}
		assert_eq!(calls.load(Ordering::SeqCst), 16);
	}

	#[tokio::test]
	async fn test_search_arc_returns_shared_arc_and_preload_deduplicates() {
		let search_calls = Arc::new(AtomicUsize::new(0));
		let fav_album_calls = Arc::new(AtomicUsize::new(0));
		let mix_calls = Arc::new(AtomicUsize::new(0));
		let genre_calls = Arc::new(AtomicUsize::new(0));
		let ready = Arc::new(tokio::sync::Barrier::new(3));
		let ready_srv = Arc::clone(&ready);
		let genre_calls_srv = Arc::clone(&genre_calls);
		let search_calls_srv = Arc::clone(&search_calls);
		let fav_album_calls_srv = Arc::clone(&fav_album_calls);
		let mix_calls_srv = Arc::clone(&mix_calls);

		let server = MockServer::start(move |req: MockRequest| {
			if req.path.contains("Mixes/me") {
				mix_calls_srv.fetch_add(1, Ordering::SeqCst);
			}
			let ready = Arc::clone(&ready_srv);
			let genre_calls = Arc::clone(&genre_calls_srv);
			let search_calls = Arc::clone(&search_calls_srv);
			let fav_album_calls = Arc::clone(&fav_album_calls_srv);
			async move {
				if req.path.starts_with("/search") {
					search_calls.fetch_add(1, Ordering::SeqCst);
					MockResponse::json(
						200,
						r#"{"artists":{"limit":10,"offset":0,"totalNumberOfItems":1,"items":[{"id":71001,"name":"Arc Artist"}]}}"#,
					)
				} else if req.path.contains("/favorites/albums") {
					fav_album_calls.fetch_add(1, Ordering::SeqCst);
					MockResponse::json(200, r#"{"items":[{"item":{"id":991235}}]}"#)
				} else if req.path.starts_with("/genres") {
					genre_calls.fetch_add(1, Ordering::SeqCst);
					ready.wait().await;
					MockResponse::json(200, r#"[{"name":"Jazz","path":"jazz"}]"#)
				} else if req.path.contains("/playlists") {
					ready.wait().await;
					MockResponse::json(200, r#"{"items":[]}"#)
				} else if req.path.contains("/favorites/") {
					MockResponse::json(200, r#"{"items":[]}"#)
				} else {
					MockResponse::json(200, r#"{"included":[]}"#)
				}
			}
		})
		.await;

		let creds = TidalCredentials::new("api-tok", "cid", "csec");
		let mut session = Session::new(
			SessionOptions {
				country_code: Some(format!("PRELOAD_{}", uuid::Uuid::new_v4())),
				access_token: Some("tok".to_string()),
				credentials: Some(creds),
				..Default::default()
			},
			None,
		)
		.with_test_endpoints(server.base_url.clone(), server.base_url.clone());
		session.user_id = Some(991_234);
		let api = TidalApi::new(Arc::new(session), false);

		let query = format!("arc-dedup-{}", uuid::Uuid::new_v4());
		let r1 = api
			.search_arc(&query, 10, 0)
			.await
			.expect("first search_arc");
		let r2 = api
			.search_arc(&query, 10, 0)
			.await
			.expect("cached search_arc");
		assert!(Arc::ptr_eq(&r1, &r2));
		assert_eq!(search_calls.load(Ordering::SeqCst), 1);

		for _ in 0..8 {
			api.preload();
		}
		tokio::time::timeout(Duration::from_secs(3), ready.wait())
			.await
			.expect("favorites load while the genre response is pending");
		let genres = api.get_categories_arc().await.expect("preloaded genres");
		assert_eq!(genres[0].path, "jazz");
		assert_eq!(genre_calls.load(Ordering::SeqCst), 1);
		assert_eq!(fav_album_calls.load(Ordering::SeqCst), 1);
		assert!(ALBUM_CACHE.contains_key(&991235));
		assert_eq!(mix_calls.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn test_get_genre_tracks_encodes_segment_and_blocks_traversal() {
		let seen_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
		let seen_paths_srv = Arc::clone(&seen_paths);

		let server = MockServer::start(move |req: MockRequest| {
			let seen = Arc::clone(&seen_paths_srv);
			async move {
				seen.lock().unwrap().push(req.path);
				MockResponse::json(
					200,
					r#"{"limit":10,"offset":0,"totalNumberOfItems":0,"items":[]}"#,
				)
			}
		})
		.await;

		let creds = TidalCredentials::new("api-tok", "cid", "csec");
		let session = Arc::new(
			Session::new(
				SessionOptions {
					country_code: Some("US".to_string()),
					access_token: Some("tok".to_string()),
					credentials: Some(creds),
					..Default::default()
				},
				None,
			)
			.with_test_endpoints(server.base_url.clone(), server.base_url.clone()),
		);
		let api = TidalApi::new(session, false);

		assert!(api.get_genre_tracks("../users/me", 10, 0).await.is_err());
		assert!(api.get_genre_tracks("Pop?foo=bar", 10, 0).await.is_err());
		assert!(seen_paths.lock().unwrap().is_empty());

		let res = api
			.get_genre_tracks("R&B", 10, 0)
			.await
			.expect("encoded genre path should succeed");
		assert!(res.items.is_empty());
		let paths = seen_paths.lock().unwrap();
		assert_eq!(paths.len(), 1);
		assert!(paths[0].starts_with("/genres/R%26B/tracks?"));
	}

	#[tokio::test]
	async fn cancelled_entity_owner_releases_waiters_and_failed_loads_can_retry() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				match call {
					0 => MockResponse::json(404, "{}"),
					_ => MockResponse::json(200, r#"{"id":971081}"#),
				}
			}
		})
		.await;
		let api = browsing_api(&server, "ENTITY_RETRY");
		let mut owner = Box::pin(api.get_cached_entity_arc(
			"track",
			&TRACK_CACHE,
			971081,
			Track::shrink_for_cache,
			std::future::pending,
		));
		let mut waiter = Box::pin(api.get_track_arc(971081));
		tokio::select! {
			biased;
			_ = &mut owner => panic!("owner must be pending"),
			_ = &mut waiter => panic!("waiter must be pending"),
			_ = std::future::ready(()) => {}
		}
		drop(owner);
		let (first, second) = tokio::time::timeout(Duration::from_secs(3), async {
			tokio::join!(biased; waiter, api.get_track_arc(971081))
		})
		.await
		.expect("waiters released");
		assert!(matches!(first, Err(TidalError::ResourceNotFound(..))));
		let track = second.expect("retry succeeded");
		let cached = api.get_track_arc(971081).await.expect("cached track");
		assert!(Arc::ptr_eq(&track, &cached));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn test_entity_arc_caches_and_generic_add_tracks_to_playlist() {
		let calls = Arc::new(AtomicUsize::new(0));
		let calls_srv = Arc::clone(&calls);
		let posted_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
		let posted_bodies_srv = Arc::clone(&posted_bodies);

		let server = MockServer::start(move |req: MockRequest| {
			let calls = Arc::clone(&calls_srv);
			let posted = Arc::clone(&posted_bodies_srv);
			async move {
				calls.fetch_add(1, Ordering::SeqCst);
				if req.path.starts_with("/albums/") {
					MockResponse::json(200, r#"{"id":66001,"title":"Arc Album"}"#)
				} else if req.path.starts_with("/tracks/") {
					MockResponse::json(200, r#"{"id":66002,"title":"Arc Track"}"#)
				} else if req.path.starts_with("/artists/") {
					MockResponse::json(200, r#"{"id":66003,"name":"Arc Artist"}"#)
				} else if req.path.starts_with("/playlists/") && req.path.contains("/items") {
					posted.lock().unwrap().push(req.body);
					MockResponse::json(200, "")
				} else {
					MockResponse::json(404, r#"{"error":"not_found"}"#)
				}
			}
		})
		.await;

		ALBUM_CACHE.invalidate(&66001);
		TRACK_CACHE.invalidate(&66002);
		ARTIST_CACHE.invalidate(&66003);

		let creds = TidalCredentials::new("api-tok", "cid", "csec");
		let session = Arc::new(
			Session::new(
				SessionOptions {
					country_code: Some("US".to_string()),
					access_token: Some("tok".to_string()),
					credentials: Some(creds),
					..Default::default()
				},
				None,
			)
			.with_test_endpoints(server.base_url.clone(), server.base_url.clone()),
		);
		let api = TidalApi::new(session, false);

		let (a1, a2) = tokio::join!(api.get_album_arc(66001), api.get_album_arc(66001));
		let (a1, a2) = (a1.expect("album1"), a2.expect("album2"));
		assert!(Arc::ptr_eq(&a1, &a2));

		let (t1, t2) = tokio::join!(api.get_track_arc(66002), api.get_track_arc(66002));
		let (t1, t2) = (t1.expect("track1"), t2.expect("track2"));
		assert!(Arc::ptr_eq(&t1, &t2));

		let (ar1, ar2) = tokio::join!(api.get_artist_arc(66003), api.get_artist_arc(66003));
		let (ar1, ar2) = (ar1.expect("artist1"), ar2.expect("artist2"));
		assert!(Arc::ptr_eq(&ar1, &ar2));
		assert_eq!(calls.load(Ordering::SeqCst), 3);

		let owned_ids = vec!["101".to_string(), "202".to_string()];
		api.add_tracks_to_playlist("pl-1", &owned_ids)
			.await
			.expect("add String slice");
		api.add_tracks_to_playlist("pl-1", &["303", "404"])
			.await
			.expect("add &str slice");

		let bodies = posted_bodies.lock().unwrap();
		assert_eq!(bodies.len(), 2);
		assert!(bodies[0].contains("trackIds=101%2C202"));
		assert!(bodies[1].contains("trackIds=303%2C404"));

		ALBUM_CACHE.invalidate(&66001);
		TRACK_CACHE.invalidate(&66002);
		ARTIST_CACHE.invalidate(&66003);
	}
}
