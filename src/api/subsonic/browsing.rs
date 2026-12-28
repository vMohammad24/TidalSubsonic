mod discography;
mod releases;

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::api::error::AppError;
use crate::api::listenbrainz::LISTENBRAINZ_CLIENT;
use crate::api::subsonic::models::{
	Album, AlbumList, Artist, Child, Directory, Index, Indexes, InternetRadioStations, MusicFolder,
	MusicFolders, SimilarSongs, SubsonicResponseWrapper, TopSongs,
};
use crate::api::subsonic::response::{ApiResult, SubsonicResponder};
use crate::api::subsonic::visibility::VisibilityPolicy;
use crate::api::subsonic::{mapping, middleware::SubsonicContext};
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, GenrePage, OPENAPI_PAGE_SIZE, TRACK_CACHE};
use crate::tidal::error::TidalError;
use crate::tidal::manager::TidalClientManager;
use crate::tidal::models::entities::{
	Album as TidalAlbum, Artist as TidalArtist, Category, SearchResultItems, Track,
};
use crate::util::http_client::QsQuery;
use actix_web::{Responder, web};
use chrono::Datelike;
use futures_util::future::Either;
use futures_util::{StreamExt, stream};
use moka::sync::Cache;
use rand::seq::{IteratorRandom, SliceRandom};
use serde::Deserialize;
use tokio::sync::Notify;

const DEFAULT_RANDOM_GENRE: &str = "Pop";
const GENRE_COUNT_CONCURRENCY: usize = 20;
const MUSIC_FOLDER_ID: i32 = 1;
const IGNORED_ARTICLES: &str = "The A An";

static ARTIST_INDEX_REVISIONS: LazyLock<Cache<String, (u64, u64)>> =
	LazyLock::new(|| Cache::new(10_000));

const INDEX_LETTERS: [&str; 27] = [
	"#", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R",
	"S", "T", "U", "V", "W", "X", "Y", "Z",
];

#[derive(Deserialize)]
pub struct IdQuery {
	pub id: String,
	pub count: Option<i32>,
}

pub async fn get_music_folders() -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.music_folders = Some(MusicFolders {
		music_folder: vec![MusicFolder {
			id: MUSIC_FOLDER_ID,
			name: Cow::Borrowed("Tidal"),
		}],
	});
	SubsonicResponder(resp)
}

#[derive(Deserialize, Default)]
#[serde(transparent)]
pub struct MusicFolderFilter(
	#[serde(deserialize_with = "crate::util::http_client::deserialize_list")] Option<Vec<String>>,
);

impl MusicFolderFilter {
	pub(super) fn error(&self) -> Option<SubsonicResponder> {
		self.0
			.as_ref()
			.filter(|ids| {
				ids.iter()
					.any(|id| id.parse().ok() != Some(MUSIC_FOLDER_ID))
			})
			.map(|_| {
				SubsonicResponder(SubsonicResponseWrapper::error(70, "Music folder not found"))
			})
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryQuery {
	#[serde(default)]
	pub music_folder_id: MusicFolderFilter,
	pub if_modified_since: Option<u64>,
}

pub async fn get_indexes(
	query: QsQuery<LibraryQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	artist_index(&subsonic_ctx, &query, false).await
}

pub async fn get_artists(
	query: QsQuery<LibraryQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	artist_index(&subsonic_ctx, &query, true).await
}

fn artist_sort_name(name: &str) -> &str {
	let name = name.trim();
	if let Some((first, rest)) = name.split_once(char::is_whitespace)
		&& IGNORED_ARTICLES
			.split_ascii_whitespace()
			.any(|a| a.eq_ignore_ascii_case(first))
	{
		return rest.trim_start();
	}
	name
}

fn artist_bucket(name: &str) -> usize {
	match artist_sort_name(name).as_bytes().first() {
		Some(b @ b'A'..=b'Z') => (b - b'A' + 1) as usize,
		Some(b @ b'a'..=b'z') => (b - b'a' + 1) as usize,
		_ => 0,
	}
}

fn index_last_modified(user: &str, indexes: &[Index]) -> u64 {
	let mut hash = DefaultHasher::new();
	for artist in indexes.iter().flat_map(|index| &index.artist) {
		artist.id.hash(&mut hash);
		artist.name.hash(&mut hash);
		artist.cover_art.hash(&mut hash);
		artist.album_count.hash(&mut hash);
		artist.starred.hash(&mut hash);
		artist.stats.user_rating.hash(&mut hash);
		artist
			.stats
			.average_rating
			.map(f64::to_bits)
			.hash(&mut hash);
		artist.stats.play_count.hash(&mut hash);
		artist.stats.played.hash(&mut hash);
		artist.roles.hash(&mut hash);
		artist.artist_image_url.hash(&mut hash);
	}
	let fingerprint = hash.finish();
	ARTIST_INDEX_REVISIONS
		.entry_by_ref(user)
		.and_upsert_with(|previous| {
			let now = chrono::Utc::now().timestamp_millis() as u64;
			let modified = match previous.map(|e| e.into_value()) {
				Some((last, time)) if last == fingerprint => time,
				Some((_, time)) => now.max(time.saturating_add(1)),
				None => now,
			};
			(fingerprint, modified)
		})
		.into_value()
		.1
}

async fn artist_index(
	subsonic_ctx: &SubsonicContext,
	query: &LibraryQuery,
	as_artists_node: bool,
) -> SubsonicResponder {
	if let Some(error) = query.music_folder_id.error() {
		return error;
	}
	let mut buckets: [Vec<Artist>; 27] = std::array::from_fn(|_| Vec::new());

	{
		let starred_lookup = subsonic_ctx.starred_lookup();
		let starred = starred_lookup.read();

		for (_, tidal_artist) in ARTIST_CACHE.iter() {
			if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
				continue;
			}
			let artist = mapping::map_tidal_artist_ref_with_starred(&tidal_artist, &starred);
			let bucket_idx = artist_bucket(&artist.name);
			buckets[bucket_idx].push(artist);
		}
	}

	let non_empty_count = buckets.iter().filter(|b| !b.is_empty()).count();
	let mut indexes = Vec::with_capacity(non_empty_count);
	for (i, mut artists) in buckets.into_iter().enumerate() {
		if artists.is_empty() {
			continue;
		}
		artists.sort_unstable_by(|a, b| {
			cmp_lowercase(artist_sort_name(&a.name), artist_sort_name(&b.name))
				.then_with(|| a.id.cmp(&b.id))
		});
		indexes.push(Index {
			name: Cow::Borrowed(INDEX_LETTERS[i]),
			artist: artists,
		});
	}

	let mut resp = SubsonicResponseWrapper::ok();
	let payload = Some(Indexes {
		last_modified: 0,
		ignored_articles: Some(Cow::Borrowed(IGNORED_ARTICLES)),
		index: indexes,
	});
	if as_artists_node {
		resp.response.artists = payload;
	} else {
		resp.response.indexes = payload;
	}
	resp.enrich(subsonic_ctx).await;
	if let Some(payload) = resp
		.response
		.artists
		.as_mut()
		.or(resp.response.indexes.as_mut())
	{
		payload.last_modified = index_last_modified(&subsonic_ctx.user, &payload.index);
		if query
			.if_modified_since
			.is_some_and(|since| since >= payload.last_modified)
		{
			payload.index.clear();
		}
	}
	SubsonicResponder(resp)
}

#[derive(Deserialize)]
pub struct TopSongsQuery {
	pub id: Option<String>,
	#[serde(rename = "artistId")]
	pub artist_id: Option<String>,
	pub artist: Option<String>,
	pub count: Option<i32>,
}

pub async fn get_top_songs(
	query: QsQuery<TopSongsQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;

	let count = query.count.unwrap_or(50).clamp(0, 500) as u32;
	let id = query.id.as_deref().or(query.artist_id.as_deref());
	let name = query
		.artist
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty());
	if id.is_none() && name.is_none() {
		return SubsonicResponder(SubsonicResponseWrapper::error(10, "Missing artist or id"));
	}
	let artist_id = if let Some(id) = id {
		let Ok(id @ 1..) = id.parse::<i64>() else {
			return SubsonicResponder(SubsonicResponseWrapper::error(70, "Invalid artist ID"));
		};
		Some(id)
	} else if let Some(name) = name.filter(|_| count > 0) {
		let results = match Box::pin(api.search_music(name, 1, 0, false, false, true)).await {
			Ok(results) => results,
			Err(error) => {
				return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
			}
		};
		results
			.artists
			.as_ref()
			.and_then(|artists| artists.items.first())
			.map(|a| a.id)
	} else {
		None
	};

	let mut resp = SubsonicResponseWrapper::ok();
	let song = if let Some(artist_id) = artist_id.filter(|_| count > 0) {
		let top_tracks = match api
			.artist_top_tracks_arc(artist_id, count.max(OPENAPI_PAGE_SIZE))
			.await
		{
			Ok(page) => page,
			Err(error) => {
				return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
			}
		};
		ranked_songs(&subsonic_ctx, &top_tracks, count)
	} else {
		Vec::new()
	};
	resp.response.top_songs = Some(TopSongs { song });
	resp.enrich(&subsonic_ctx).await;
	SubsonicResponder(resp)
}

async fn is_track_seed(
	visibility: &VisibilityPolicy,
	id: i64,
	lookup: impl Future<Output = Result<Arc<Track>, TidalError>>,
) -> Result<bool, TidalError> {
	let hidden = || TidalError::ResourceNotFound("song".into(), id.to_string());
	if !visibility.allows_track_id(id) {
		return Err(hidden());
	}
	if visibility.is_empty() {
		return Ok(true);
	}
	match lookup.await {
		Ok(track) if visibility.allows_track(&track) => Ok(true),
		Ok(_) => Err(hidden()),
		Err(TidalError::ResourceNotFound(..)) => Ok(false),
		Err(error) => Err(error),
	}
}

async fn recommendations(
	ctx: &SubsonicContext,
	id: i64,
	limit: u32,
) -> Result<Arc<[Arc<Track>]>, TidalError> {
	let api = &ctx.tidal_api;
	let not_found = || TidalError::ResourceNotFound("song".into(), id.to_string());
	if is_track_seed(&ctx.visibility, id, api.get_track_arc(id)).await? {
		match api.track_recommendations_arc(id, limit).await {
			Err(TidalError::ResourceNotFound(..)) => {}
			result => return result,
		}
	}
	let seeds = if ARTIST_CACHE.contains_key(&id) && !ALBUM_CACHE.contains_key(&id) {
		api.get_artist_top_tracks(id, 1, 0).await?
	} else {
		match api.get_album_tracks(id, 1, 0).await {
			Err(TidalError::ResourceNotFound(..)) => api.get_artist_top_tracks(id, 1, 0).await?,
			result => result?,
		}
	};
	let seed = seeds
		.items
		.into_iter()
		.find(|track| track.id > 0 && track.id != id && ctx.visibility.allows_track(track))
		.ok_or_else(not_found)?;
	api.track_recommendations_arc(seed.id, limit).await
}

pub async fn get_similar_songs(
	req: actix_web::HttpRequest,
	query: QsQuery<IdQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	let limit = query.count.unwrap_or(50).clamp(0, 500) as u32;

	let Ok(track_id @ 1..) = query.id.parse::<i64>() else {
		return SubsonicResponder(SubsonicResponseWrapper::error(70, "Invalid ID format"));
	};

	let song = if limit == 0 {
		Vec::new()
	} else {
		let recommendations =
			match recommendations(&subsonic_ctx, track_id, limit.max(OPENAPI_PAGE_SIZE)).await {
				Ok(page) => page,
				Err(TidalError::ResourceNotFound(..)) => {
					return SubsonicResponder(SubsonicResponseWrapper::error(
						70,
						"Song not found or recommendations not available",
					));
				}
				Err(error) => {
					return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
				}
			};
		ranked_songs(&subsonic_ctx, &recommendations, limit)
	};

	let mut resp = SubsonicResponseWrapper::ok();
	let result = Some(SimilarSongs { song });
	if req.path().contains("getSimilarSongs2") {
		resp.response.similar_songs2 = result;
	} else {
		resp.response.similar_songs = result;
	}
	resp.enrich(&subsonic_ctx).await;
	SubsonicResponder(resp)
}

fn album_artist(album: &TidalAlbum) -> Option<&TidalArtist> {
	album
		.artist
		.as_ref()
		.or_else(|| album.artists.as_deref()?.first())
}

async fn resolve_artist<T>(
	visibility: &VisibilityPolicy,
	mut id: i64,
	lookup: impl AsyncFn(i64) -> Result<Arc<TidalArtist>, TidalError>,
	alias: impl Future<Output = Result<i64, TidalError>>,
	details: impl AsyncFn(i64) -> T,
) -> Option<(Arc<TidalArtist>, T)> {
	let mut alias = Some(alias);
	loop {
		let result = tokio::try_join!(lookup(id), async {
			Ok(if visibility.allows_artist_id(id) {
				Some(details(id).await)
			} else {
				None
			})
		});
		match result {
			Ok((artist, extra)) if visibility.allows_artist(&artist) => {
				let extra = match extra {
					Some(extra) if artist.id == id => extra,
					_ => details(artist.id).await,
				};
				return Some((artist, extra));
			}
			Err(TidalError::ResourceNotFound(..)) => id = alias.take()?.await.ok()?,
			_ => return None,
		}
	}
}

async fn artist_alias(ctx: &SubsonicContext, id: i64) -> Result<i64, TidalError> {
	let api = &ctx.tidal_api;
	let artist_id = match api.get_album_arc(id).await {
		Ok(album) => album_artist(&album)
			.filter(|_| ctx.visibility.allows_album(&album))
			.map(|a| a.id),
		Err(TidalError::ResourceNotFound(..)) => {
			let track = api.get_track_arc(id).await?;
			ctx.visibility
				.allows_track(&track)
				.then(|| track.artists.first().unwrap_or(&track.artist).id)
		}
		Err(error) => return Err(error),
	};
	artist_id
		.filter(|&id| id > 0)
		.ok_or_else(|| TidalError::ResourceNotFound("artist".to_string(), id.to_string()))
}

async fn prefer_album<A, B>(
	album: impl Future<Output = Result<A, TidalError>>,
	hint: &Notify,
	alias: impl Future<Output = B>,
	missing: impl Fn(&TidalError) -> bool,
) -> Result<Either<A, B>, TidalError> {
	let alias = async {
		hint.notified().await;
		alias.await
	};
	tokio::pin!(album, alias);
	let (result, early) = tokio::select! {
		biased;
		result = &mut album => (result, None),
		value = &mut alias => (album.await, Some(value)),
	};
	match result {
		Err(error) if missing(&error) => {
			let value = match early {
				Some(value) => value,
				None => {
					hint.notify_one();
					alias.await
				}
			};
			Ok(Either::Right(value))
		}
		other => other.map(Either::Left),
	}
}

async fn album_info(
	ctx: &SubsonicContext,
	id: i64,
) -> Result<Option<super::models::AlbumInfo>, TidalError> {
	let api = &ctx.tidal_api;
	reviewed_album(&ctx.visibility, id, api.get_album_arc(id), async |id| {
		api.get_album_review(id).await.ok().flatten()
	})
	.await
}

async fn reviewed_album(
	visibility: &VisibilityPolicy,
	id: i64,
	album: impl Future<Output = Result<Arc<TidalAlbum>, TidalError>>,
	review: impl AsyncFn(i64) -> Option<Arc<str>>,
) -> Result<Option<super::models::AlbumInfo>, TidalError> {
	let (album, early) = tokio::try_join!(album, async {
		Ok(if visibility.is_empty() {
			Some(review(id).await)
		} else {
			None
		})
	})?;
	if !visibility.allows_album(&album) {
		return Ok(None);
	}
	let review = match early {
		Some(notes) if album.id == id => notes,
		_ => review(album.id).await,
	};
	Ok(Some(album_info_fields(&album, review)))
}

fn album_info_fields(album: &TidalAlbum, review: Option<Arc<str>>) -> super::models::AlbumInfo {
	let cover = album.cover.as_deref();
	let notes = review
		.map(|text| clean_artist_bio(&text))
		.filter(|notes| !notes.is_empty());
	super::models::AlbumInfo {
		notes,
		music_brainz_id: None,
		small_image_url: cover.map(|c| mapping::build_tidal_image_url(c, "/320x320.jpg")),
		medium_image_url: cover.map(|c| mapping::build_tidal_image_url(c, "/750x750.jpg")),
		large_image_url: cover.map(|c| mapping::build_tidal_image_url(c, "/1280x1280.jpg")),
		last_fm_url: None,
	}
}

async fn track_album_info(ctx: &SubsonicContext, id: i64) -> Option<super::models::AlbumInfo> {
	let api = &ctx.tidal_api;
	let track = api.get_track_arc(id).await.ok()?;
	if !ctx.visibility.allows_track(&track) {
		return None;
	}
	let album = &track.album;
	if ctx.visibility.is_empty()
		&& album.id > 0
		&& album.id != id
		&& album
			.cover
			.as_deref()
			.is_some_and(|cover| !cover.is_empty())
		&& album.duration.is_some()
		&& album.number_of_tracks.is_some()
		&& !ALBUM_CACHE.contains_key(&album.id)
	{
		let review = api.get_album_review(album.id).await.ok().flatten();
		return Some(album_info_fields(album, review));
	}
	album_info(ctx, album.id).await.ok().flatten()
}

pub async fn get_album_info(
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	if let Ok(id) = query.id.parse::<i64>() {
		let hint = Notify::new();
		if subsonic_ctx.visibility.is_empty()
			&& TRACK_CACHE.contains_key(&id)
			&& !ALBUM_CACHE.contains_key(&id)
		{
			hint.notify_one();
		}
		let info = match prefer_album(
			album_info(&subsonic_ctx, id),
			&hint,
			track_album_info(&subsonic_ctx, id),
			|error| matches!(error, TidalError::ResourceNotFound(..)),
		)
		.await
		{
			Ok(Either::Left(info) | Either::Right(info)) => info,
			Err(error) => {
				return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
			}
		};

		if let Some(info) = info {
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.album_info = Some(info);
			return SubsonicResponder(resp);
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::error(70, "Album not found"))
}

#[derive(Deserialize)]
pub struct GetArtistInfoQuery {
	pub id: String,
	pub count: Option<i32>,
}

fn resolve_artist_info_similar_limit(count: Option<i32>) -> u32 {
	count.unwrap_or(20).clamp(0, 500) as u32
}

pub async fn get_artist_info(
	req: actix_web::HttpRequest,
	query: QsQuery<GetArtistInfoQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let is_v2 = req.path().contains("getArtistInfo2");
	let api = &subsonic_ctx.tidal_api;
	let similar_limit = resolve_artist_info_similar_limit(query.count);

	let details = async |id| {
		tokio::join!(api.get_artist_bio_arc(id), async {
			if similar_limit == 0 {
				None
			} else {
				api.get_similar_artists(id, similar_limit, 0).await.ok()
			}
		})
	};
	if let Ok(id) = query.id.parse::<i64>()
		&& let Some((artist, (bio_res, similars))) = resolve_artist(
			&subsonic_ctx.visibility,
			id,
			|id| api.get_artist_arc(id),
			artist_alias(&subsonic_ctx, id),
			details,
		)
		.await
	{
		let bio_str = bio_res
			.ok()
			.map(|bio| clean_artist_bio(&bio.text))
			.filter(|bio| !bio.is_empty());

		let similar_artists = if let Some(similars) = similars {
			mapping::map_tidal_artists_batch(
				similars
					.items
					.into_iter()
					.filter(|artist| subsonic_ctx.visibility.allows_artist(artist))
					.take(similar_limit as usize),
				&subsonic_ctx,
				true,
			)
		} else {
			Vec::new()
		};

		let picture = artist
			.picture
			.as_deref()
			.or(artist.selected_album_cover_fallback.as_deref());
		let info = crate::api::subsonic::models::ArtistInfoBase {
			biography: bio_str,
			similar_artist: if similar_artists.is_empty() {
				None
			} else {
				Some(similar_artists)
			},
			small_image_url: picture.map(|p| mapping::build_tidal_image_url(p, "/750x750.jpg")),
			medium_image_url: picture.map(|p| mapping::build_tidal_image_url(p, "/1000x1000.jpg")),
			large_image_url: picture.map(|p| mapping::build_tidal_image_url(p, "/1500x1500.jpg")),
			last_fm_url: None,
		};

		let mut resp = SubsonicResponseWrapper::ok();
		if is_v2 {
			resp.response.artist_info2 = Some(info);
		} else {
			resp.response.artist_info = Some(info);
		}
		resp.enrich(&subsonic_ctx).await;
		return SubsonicResponder(resp);
	}

	SubsonicResponder(SubsonicResponseWrapper::error(70, "Artist not found"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RandomSongsQuery {
	pub size: Option<i32>,
	pub genre: Option<String>,
	pub from_year: Option<i32>,
	pub to_year: Option<i32>,
	#[serde(default)]
	pub music_folder_id: MusicFolderFilter,
}

impl RandomSongsQuery {
	fn matches_year(&self, track: &Track) -> bool {
		if self.from_year.is_none() && self.to_year.is_none() {
			return true;
		}
		let year = mapping::extract_year(track.release_date.as_deref())
			.or_else(|| mapping::extract_year(track.album.release_date.as_deref()))
			.or_else(|| {
				ALBUM_CACHE
					.get(&track.album.id)
					.and_then(|album| mapping::extract_year(album.release_date.as_deref()))
			})
			.or_else(|| mapping::extract_year(track.stream_start_date.as_deref()));
		album_matches_year_filter(year, self.from_year, self.to_year)
	}
}

const WIMP_OPEN_PREFIX: &str = "[wimpLink";
const WIMP_CLOSE_TAG: &str = "[/wimpLink]";

fn strip_html_tags(input: &str) -> Cow<'_, str> {
	let Some(first_lt) = input.find('<') else {
		return Cow::Borrowed(input);
	};

	let mut out: Option<String> = None;
	let mut copied_until = 0;
	let mut cursor = first_lt;

	while let Some(rel_lt) = input[cursor..].find('<') {
		let lt = cursor + rel_lt;
		let after_lt = lt + 1;
		let Some(rel_gt) = input[after_lt..].find('>') else {
			break;
		};
		if rel_gt == 0 {
			cursor = after_lt + 1;
			continue;
		}
		let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
		buf.push_str(&input[copied_until..lt]);
		copied_until = after_lt + rel_gt + 1;
		cursor = copied_until;
	}

	match out {
		Some(mut buf) => {
			buf.push_str(&input[copied_until..]);
			Cow::Owned(buf)
		}
		None => Cow::Borrowed(input),
	}
}

fn strip_wimp_links(input: &str) -> Cow<'_, str> {
	if !input.contains(WIMP_OPEN_PREFIX) {
		return Cow::Borrowed(input);
	}

	let mut out: Option<String> = None;
	let mut line_start = 0;

	for line in input.split_inclusive('\n') {
		let line_body = line.strip_suffix('\n').unwrap_or(line);
		let mut pos = 0;

		while let Some(rel_open) = line_body[pos..].find(WIMP_OPEN_PREFIX) {
			let open_start = pos + rel_open;
			let after_prefix = open_start + WIMP_OPEN_PREFIX.len();
			let Some(rel_open_end) = line_body[after_prefix..].find(']') else {
				break;
			};
			let content_start = after_prefix + rel_open_end + 1;
			let Some(rel_close) = line_body[content_start..].find(WIMP_CLOSE_TAG) else {
				break;
			};
			let content_end = content_start + rel_close;

			let buf = out.get_or_insert_with(|| {
				let mut s = String::with_capacity(input.len());
				s.push_str(&input[..line_start]);
				s
			});
			buf.push_str(&line_body[pos..open_start]);
			buf.push_str(&line_body[content_start..content_end]);
			pos = content_end + WIMP_CLOSE_TAG.len();
		}

		if let Some(buf) = out.as_mut() {
			buf.push_str(&line[pos..]);
		}
		line_start += line.len();
	}

	match out {
		Some(buf) => Cow::Owned(buf),
		None => Cow::Borrowed(input),
	}
}

fn strip_bio_footer(input: &str) -> &str {
	let last_line_start = input.rfind('\n').map_or(0, |idx| idx + 1);
	match input[last_line_start..].find('~') {
		Some(rel_tilde) => &input[..last_line_start + rel_tilde],
		None => input,
	}
}

fn clean_artist_bio(text: &str) -> String {
	let without_tags = strip_html_tags(text);
	let without_wimp = match without_tags {
		Cow::Borrowed(s) => strip_wimp_links(s),
		Cow::Owned(s) => match strip_wimp_links(&s) {
			Cow::Borrowed(_) => Cow::Owned(s),
			Cow::Owned(cleaned) => Cow::Owned(cleaned),
		},
	};

	let (start, end) = {
		let without_footer = strip_bio_footer(&without_wimp);
		let after_start = without_footer.trim_start();
		let start = without_footer.len() - after_start.len();
		let trimmed = after_start.trim_end();
		(start, start + trimmed.len())
	};

	match without_wimp {
		Cow::Owned(mut s) if start == 0 => {
			s.truncate(end);
			s
		}
		other => other[start..end].to_string(),
	}
}

fn pick_random_genre_path<'a>(categories: &'a [Category], rng: &mut impl rand::Rng) -> &'a str {
	categories
		.iter()
		.filter(|cat| cat.has_tracks != Some(false))
		.map(|cat| cat.path.trim())
		.filter(|path| !path.is_empty())
		.choose(rng)
		.unwrap_or(DEFAULT_RANDOM_GENRE)
}

fn genre_name<'a>(path: &'a str, categories: &'a [Category]) -> &'a str {
	categories
		.iter()
		.find(|cat| cat.path.trim() == path)
		.map(|cat| cat.name.trim())
		.filter(|name| !name.is_empty())
		.unwrap_or(path)
}

async fn visible_page<T, F, Fut>(
	offset: u32,
	size: usize,
	filtered: bool,
	mut fetch: F,
	visible: impl Fn(&T) -> bool,
) -> Result<(Vec<T>, Option<usize>), TidalError>
where
	F: FnMut(u32, u32) -> Fut,
	Fut: Future<Output = Result<SearchResultItems<T>, TidalError>>,
{
	if size == 0 {
		return Ok((Vec::new(), None));
	}
	if !filtered {
		let mut result = fetch(size as u32, offset).await?;
		result.items.truncate(size);
		let total = result
			.total_number_of_items
			.and_then(|n| usize::try_from(n).ok());
		return Ok((result.items, total));
	}
	let mut items = Vec::with_capacity(size);
	let mut seen = 0usize;
	let mut start = 0u32;
	let mut limit = offset.saturating_add(size as u32).clamp(32, 500);
	for _ in 0..512 {
		let page = fetch(limit, start).await?;
		if page.items.is_empty() {
			return Ok((items, Some(seen)));
		}
		if page.offset.is_some_and(|n| n != start as i32) {
			return Err(TidalError::Unexpected(
				"Inconsistent Tidal page offset".into(),
			));
		}
		let received = page.items.len() as u32;
		start = start.saturating_add(received);
		let page_size = page.limit.filter(|&n| n > 0).map_or(limit, |n| n as u32);
		let exhausted = page
			.total_number_of_items
			.and_then(|n| u32::try_from(n).ok())
			.map_or(received < page_size, |total| start >= total);
		for item in page.items.into_iter().filter(&visible) {
			if seen >= offset as usize && items.len() < size {
				items.push(item);
				if items.len() == size && !exhausted {
					return Ok((items, None));
				}
			}
			seen += 1;
		}
		if exhausted {
			return Ok((items, Some(seen)));
		}
		limit = (limit * 2).min(500);
	}
	Err(TidalError::Unexpected("Too many Tidal pages".into()))
}

async fn map_genre_page<T, R, F, Fut>(
	offset: u32,
	size: usize,
	filtered: bool,
	mut fetch: F,
	visible: impl Fn(&T) -> bool,
	map: impl FnOnce(&[Arc<T>]) -> R,
) -> Result<(R, Option<usize>), TidalError>
where
	F: FnMut(u32, u32) -> Fut,
	Fut: Future<Output = Result<GenrePage<T>, TidalError>>,
{
	if !filtered && size > 0 {
		let page = fetch(size as u32, offset).await?;
		let total = page
			.total_number_of_items
			.and_then(|n| usize::try_from(n).ok());
		return Ok((map(&page.items), total));
	}
	let (items, total) = visible_page(
		offset,
		size,
		filtered,
		|limit, offset| {
			let page = fetch(limit, offset);
			async move { page.await.map(Arc::unwrap_or_clone) }
		},
		|item| visible(item),
	)
	.await?;
	Ok((map(&items), total))
}

async fn next_random_genre<'a>(
	ctx: &SubsonicContext,
	categories: &'a [Category],
	limit: u32,
) -> &'a str {
	use crate::tidal::session::{CatalogPages, PageKey};
	static READ_AHEAD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

	let draw = || pick_random_genre_path(categories, &mut rand::rng());
	let api = &ctx.tidal_api;
	let (Some(db), Some(account)) = (
		&ctx.db,
		api.user_id()
			.filter(|_| limit <= 50 && !categories.is_empty()),
	) else {
		return draw();
	};
	let country = api.catalog_country();
	let key = PageKey::NextGenre(limit);
	let saved = db.load(account, &country, key).await;
	let selected = saved
		.as_deref()
		.and_then(|path| {
			categories
				.iter()
				.filter(|cat| cat.has_tracks != Some(false))
				.map(|cat| cat.path.trim())
				.find(|candidate| !candidate.is_empty() && candidate.as_bytes() == path)
		})
		.unwrap_or_else(draw);
	if let Ok(slot) = READ_AHEAD.try_acquire() {
		let next = draw().to_owned();
		let db = db.clone();
		let api = api.clone();
		tokio::spawn(async move {
			let _slot = slot;
			if api.get_genre_tracks_arc(&next, limit, 0).await.is_ok() {
				db.save(account, &country, key, next.as_bytes()).await;
			}
		});
	}
	selected
}

pub async fn get_random_songs(
	query: QsQuery<RandomSongsQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	let q = query.0;
	if let Some(error) = q.music_folder_id.error() {
		return error;
	}
	let size = q.size.unwrap_or(10).clamp(0, 500) as usize;
	let mut response = SubsonicResponseWrapper::ok();
	let mut songs = Vec::new();
	if size > 0 {
		let api = &subsonic_ctx.tidal_api;
		let requested = q.genre.as_deref().map(str::trim).filter(|g| !g.is_empty());
		let genre = api.named_genre(requested.unwrap_or_default());
		let limit = (size as u32 * 2).clamp(50, 500);
		let (path, page) = if requested.is_some() {
			let page = genre.tracks(limit, 0).await;
			(genre.path().await, page)
		} else {
			let path = next_random_genre(&subsonic_ctx, genre.categories().await, limit).await;
			(path, api.get_genre_tracks_arc(path, limit, 0).await)
		};
		let visible =
			|track: &Track| subsonic_ctx.visibility.allows_track(track) && q.matches_year(track);
		match page {
			Ok(page) => {
				let mut rng = rand::rng();
				let mut tracks = page
					.items
					.iter()
					.map(Arc::as_ref)
					.filter(|track| visible(track))
					.sample(&mut rng, size);
				tracks.shuffle(&mut rng);
				songs = mapping::map_tidal_tracks_ref_batch(tracks, &subsonic_ctx, None);
				let genre = genre_name(path, genre.categories().await);
				for song in &mut songs {
					song.add_genre(genre);
				}
			}
			Err(error) => {
				tracing::warn!(genre = path, %error, "Failed to fetch Tidal genre tracks for getRandomSongs")
			}
		}
		if requested.is_none() && songs.is_empty() {
			let mut rng = rand::rng();
			let mut tracks: Vec<_> = TRACK_CACHE
				.iter()
				.filter(|(_, track)| visible(track))
				.map(|(_, track)| track)
				.sample(&mut rng, size);
			tracks.shuffle(&mut rng);
			songs = mapping::map_tidal_tracks_ref_batch(tracks, &subsonic_ctx, None);
		}
	}
	response.response.random_songs =
		Some(crate::api::subsonic::models::RandomSongs { song: songs });
	response.enrich(&subsonic_ctx).await;
	SubsonicResponder(response)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SongsByGenreQuery {
	pub genre: Option<String>,
	pub count: Option<i32>,
	pub offset: Option<u32>,
	#[serde(default)]
	pub music_folder_id: MusicFolderFilter,
}

pub async fn get_songs_by_genre(
	query: QsQuery<SongsByGenreQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	if let Some(error) = query.music_folder_id.error() {
		return error;
	}
	let count = query.count.unwrap_or(10).clamp(0, 500) as usize;
	let offset = query.offset.unwrap_or(0);
	let api = &subsonic_ctx.tidal_api;
	let song = if count == 0 {
		Vec::new()
	} else if let Some(genre) = query
		.genre
		.as_deref()
		.map(str::trim)
		.filter(|g| !g.is_empty())
	{
		let genre = api.named_genre(genre);
		match map_genre_page(
			offset,
			count,
			!subsonic_ctx.visibility.is_empty(),
			|limit, offset| genre.tracks(limit, offset),
			|track| subsonic_ctx.visibility.allows_track(track),
			|tracks| {
				mapping::map_tidal_tracks_ref_batch(
					tracks.iter().map(Arc::as_ref),
					&subsonic_ctx,
					None,
				)
			},
		)
		.await
		{
			Ok((mut songs, _)) => {
				let name = genre_name(genre.path().await, genre.categories().await);
				for song in &mut songs {
					song.add_genre(name);
				}
				songs
			}
			Err(error) => {
				let path = genre.path().await;
				tracing::warn!(genre = path, %error, "Failed to fetch Tidal genre tracks for getSongsByGenre");
				Vec::new()
			}
		}
	} else {
		let lookup = subsonic_ctx.starred_lookup();
		let starred = lookup.read();
		super::search::paginate_cache(
			&TRACK_CACHE,
			offset as usize,
			count,
			|track| subsonic_ctx.visibility.allows_track(track),
			|track| mapping::map_tidal_track_ref_with_starred(track, &starred, None, None),
		)
	};

	let mut response = SubsonicResponseWrapper::ok();
	response.response.songs_by_genre = Some(crate::api::subsonic::models::SongsByGenre { song });
	response.enrich(&subsonic_ctx).await;
	SubsonicResponder(response)
}

pub async fn get_genres(
	query: QsQuery<LibraryQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	if let Some(error) = query.music_folder_id.error() {
		return error;
	}
	let api = &subsonic_ctx.tidal_api;
	let categories = match api.get_categories_arc().await {
		Ok(categories) => categories,
		Err(error) => {
			return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
		}
	};
	let visible = categories
		.iter()
		.filter(|cat| !cat.name.trim().is_empty() && !cat.path.trim().is_empty());
	let mut genres: Vec<_> = visible
		.clone()
		.map(|cat| crate::api::subsonic::models::Genre {
			value: cat.name.clone(),
			song_count: 0,
			album_count: 0,
		})
		.collect();
	let mut counts = stream::iter(visible.enumerate())
		.map(|(index, cat)| async move { (index, api.get_genre_totals(cat).await) })
		.buffer_unordered(GENRE_COUNT_CONCURRENCY);
	let fetch_counts = async {
		while let Some((index, result)) = counts.next().await {
			match result {
				Ok(totals) => {
					genres[index].song_count = totals.songs;
					genres[index].album_count = totals.albums;
				}
				Err(error) => {
					tracing::warn!(%error, "Unable to retrieve Tidal genre totals");
					if matches!(
						*error,
						TidalError::RateLimit
							| TidalError::RateLimitAfter(_)
							| TidalError::Authentication(_)
					) {
						break;
					}
				}
			}
		}
	};
	if tokio::time::timeout(Duration::from_secs(5), fetch_counts)
		.await
		.is_err()
	{
		tracing::warn!("Timed out fetching Tidal genre totals");
	}
	genres.sort_unstable_by(|a, b| a.value.cmp(&b.value));
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.genres = Some(crate::api::subsonic::models::Genres {
		genre: Some(genres),
	});
	SubsonicResponder(resp)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumListQuery {
	#[serde(default)]
	pub music_folder_id: MusicFolderFilter,
	pub genre: Option<String>,
	pub r#type: String,
	pub size: Option<i32>,
	pub offset: Option<i32>,
	pub from_year: Option<i32>,
	pub to_year: Option<i32>,
}

fn by_year_routes_to_newest(
	from_year: Option<i32>,
	to_year: Option<i32>,
	current_year: i32,
) -> bool {
	match (from_year, to_year) {
		(None, None) => true,
		(Some(from), None) => from >= current_year,
		(None, Some(_)) => false,
		(Some(from), Some(to)) => from >= current_year && (to >= current_year || to <= 1900),
	}
}

fn album_matches_year_filter(
	year: Option<i32>,
	from_year: Option<i32>,
	to_year: Option<i32>,
) -> bool {
	let (min_year, max_year) = match (from_year, to_year) {
		(Some(from), Some(to)) => (Some(from.min(to)), Some(from.max(to))),
		(Some(from), None) => (Some(from), None),
		(None, Some(to)) => (None, Some(to)),
		(None, None) => (None, None),
	};

	year.is_some_and(|y| min_year.is_none_or(|min| y >= min) && max_year.is_none_or(|max| y <= max))
}

fn album_primary_artist_name(album: &TidalAlbum) -> &str {
	album
		.artist
		.as_ref()
		.map(|a| a.name.trim())
		.filter(|name| !name.is_empty())
		.or_else(|| {
			album.artists.as_ref().and_then(|artists| {
				artists
					.iter()
					.map(|a| a.name.trim())
					.find(|name| !name.is_empty())
			})
		})
		.unwrap_or("")
}

#[inline]
fn cmp_lowercase(a: &str, b: &str) -> Ordering {
	if a.is_ascii() && b.is_ascii() {
		a.bytes()
			.map(|x| x.to_ascii_lowercase())
			.cmp(b.bytes().map(|x| x.to_ascii_lowercase()))
	} else {
		a.to_lowercase().cmp(&b.to_lowercase())
	}
}

#[cfg(test)]
fn sort_albums_alphabetical_by_name(albums: &mut [TidalAlbum]) {
	albums.sort_unstable_by(|a, b| cmp_lowercase(&a.title, &b.title).then_with(|| a.id.cmp(&b.id)));
}

#[cfg(test)]
fn sort_albums_alphabetical_by_artist(albums: &mut [TidalAlbum]) {
	albums.sort_unstable_by(|a, b| {
		cmp_lowercase(album_primary_artist_name(a), album_primary_artist_name(b))
			.then_with(|| cmp_lowercase(&a.title, &b.title))
			.then_with(|| a.id.cmp(&b.id))
	});
}

fn bounded_top_page<T: Ord>(
	iter: impl IntoIterator<Item = T>,
	offset: usize,
	size: usize,
) -> Vec<T> {
	let target = offset.saturating_add(size);
	if size == 0 || target == 0 {
		return Vec::new();
	}
	let mut heap: BinaryHeap<T> = BinaryHeap::with_capacity(target.min(1024));
	for item in iter {
		if heap.len() < target {
			heap.push(item);
		} else if let Some(mut top) = heap.peek_mut()
			&& item < *top
		{
			*top = item;
		}
	}
	let mut sorted = heap.into_sorted_vec();
	if offset > 0 {
		let drop_count = offset.min(sorted.len());
		sorted.drain(..drop_count);
	}
	sorted.truncate(size);
	sorted
}

struct ByIdAlbum {
	id: i64,
	album: Arc<TidalAlbum>,
}

impl PartialEq for ByIdAlbum {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id
	}
}
impl Eq for ByIdAlbum {}
impl PartialOrd for ByIdAlbum {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}
impl Ord for ByIdAlbum {
	fn cmp(&self, other: &Self) -> Ordering {
		self.id.cmp(&other.id)
	}
}

struct ByYearAlbum {
	year: i32,
	descending: bool,
	id: i64,
	album: Arc<TidalAlbum>,
}

impl PartialEq for ByYearAlbum {
	fn eq(&self, other: &Self) -> bool {
		self.year == other.year && self.id == other.id
	}
}
impl Eq for ByYearAlbum {}
impl PartialOrd for ByYearAlbum {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}
impl Ord for ByYearAlbum {
	fn cmp(&self, other: &Self) -> Ordering {
		let ord = if self.descending {
			other.year.cmp(&self.year)
		} else {
			self.year.cmp(&other.year)
		};
		ord.then_with(|| self.id.cmp(&other.id))
	}
}

struct NewestAlbum {
	id: i64,
	album: Arc<TidalAlbum>,
}

impl PartialEq for NewestAlbum {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id && self.album.release_date == other.album.release_date
	}
}
impl Eq for NewestAlbum {}
impl PartialOrd for NewestAlbum {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}
impl Ord for NewestAlbum {
	fn cmp(&self, other: &Self) -> Ordering {
		other
			.album
			.release_date
			.as_deref()
			.unwrap_or("")
			.cmp(self.album.release_date.as_deref().unwrap_or(""))
			.then_with(|| self.id.cmp(&other.id))
	}
}

struct AlphaByNameAlbum(Arc<TidalAlbum>);

impl PartialEq for AlphaByNameAlbum {
	fn eq(&self, other: &Self) -> bool {
		self.cmp(other) == Ordering::Equal
	}
}
impl Eq for AlphaByNameAlbum {}
impl PartialOrd for AlphaByNameAlbum {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}
impl Ord for AlphaByNameAlbum {
	fn cmp(&self, other: &Self) -> Ordering {
		cmp_lowercase(&self.0.title, &other.0.title).then_with(|| self.0.id.cmp(&other.0.id))
	}
}

struct AlphaByArtistAlbum(Arc<TidalAlbum>);

impl PartialEq for AlphaByArtistAlbum {
	fn eq(&self, other: &Self) -> bool {
		self.cmp(other) == Ordering::Equal
	}
}
impl Eq for AlphaByArtistAlbum {}
impl PartialOrd for AlphaByArtistAlbum {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}
impl Ord for AlphaByArtistAlbum {
	fn cmp(&self, other: &Self) -> Ordering {
		cmp_lowercase(
			album_primary_artist_name(&self.0),
			album_primary_artist_name(&other.0),
		)
		.then_with(|| cmp_lowercase(&self.0.title, &other.0.title))
		.then_with(|| self.0.id.cmp(&other.0.id))
	}
}

fn rank_history(plays: Vec<(i64, i64, chrono::DateTime<chrono::Utc>)>, frequent: bool) -> Vec<i64> {
	let mut albums = HashMap::with_capacity(plays.len());
	for (id, count, played) in plays {
		if id > 0 {
			let stats = albums.entry(id).or_insert((0i64, played));
			stats.0 = stats.0.saturating_add(count);
			stats.1 = stats.1.max(played);
		}
	}
	let mut ranked: Vec<_> = albums.into_iter().collect();
	ranked.sort_unstable_by_key(|&(id, (count, played))| {
		(Reverse(frequent.then_some(count)), Reverse(played), id)
	});
	ranked.into_iter().map(|(id, _)| id).collect()
}

async fn history_album_ids(
	ctx: &SubsonicContext,
	history: Vec<crate::db::library::AlbumHistory>,
	frequent: bool,
) -> Vec<i64> {
	if history.iter().all(|row| row.track_id.is_none()) {
		return history.into_iter().filter_map(|row| row.album_id).collect();
	}
	let check_credits = ctx.visibility.filters_artists();
	let plays = crate::util::fetch_concurrently(history, 25, |row| async move {
		let album_id = match (row.album_id, row.track_id) {
			(Some(album), Some(track)) if album > 0 && !check_credits => {
				let id = track.parse::<i64>().ok()?;
				if id <= 0
					|| !ctx.visibility.allows_track_id(id)
					|| !ctx.visibility.allows_album_id(album)
				{
					return None;
				}
				album
			}
			(_, Some(track)) => {
				super::interaction::visible_track(ctx, &track)
					.await?
					.album
					.id
			}
			(album, None) => album?,
		};
		Some((album_id, row.play_count, row.played_at))
	})
	.await;
	rank_history(plays, frequent)
}

fn cached_album_page(
	ctx: &SubsonicContext,
	list_type: &str,
	query: &AlbumListQuery,
	offset: usize,
	size: usize,
) -> (Vec<Album>, Option<usize>) {
	let filter_year =
		query.r#type == "byYear" && (query.from_year.is_some() || query.to_year.is_some());
	let mut count = 0usize;
	let albums = ALBUM_CACHE
		.iter()
		.map(|(_, album)| album)
		.filter(|album| ctx.visibility.allows_album(album))
		.filter_map(|album| {
			let year = if filter_year {
				let year = mapping::extract_year(album.release_date.as_deref());
				if !album_matches_year_filter(year, query.from_year, query.to_year) {
					return None;
				}
				year?
			} else {
				0
			};
			Some((album, year))
		})
		.inspect(|_| count += 1);
	if size == 0 {
		return (Vec::new(), Some(albums.count()));
	}
	let mapped = match list_type {
		"random" => {
			let mut sampled: Vec<_> = albums
				.map(|(album, _)| album)
				.sample(&mut rand::rng(), size);
			sampled.truncate(count.saturating_sub(offset));
			mapping::map_tidal_albums_ref_batch(sampled, ctx, None)
		}
		"byYear" => {
			let descending =
				matches!((query.from_year, query.to_year), (Some(from), Some(to)) if from > to);
			let selected = bounded_top_page(
				albums.map(|(album, year)| ByYearAlbum {
					year,
					descending,
					id: album.id,
					album,
				}),
				offset,
				size,
			);
			mapping::map_tidal_albums_ref_batch(selected.into_iter().map(|e| e.album), ctx, None)
		}
		"newest" => {
			let selected = bounded_top_page(
				albums.map(|(album, _)| NewestAlbum {
					id: album.id,
					album,
				}),
				offset,
				size,
			);
			mapping::map_tidal_albums_ref_batch(selected.into_iter().map(|e| e.album), ctx, None)
		}
		"alphabeticalByName" => {
			let selected = bounded_top_page(
				albums.map(|(album, _)| AlphaByNameAlbum(album)),
				offset,
				size,
			);
			mapping::map_tidal_albums_ref_batch(selected.into_iter().map(|e| e.0), ctx, None)
		}
		"alphabeticalByArtist" => {
			let selected = bounded_top_page(
				albums.map(|(album, _)| AlphaByArtistAlbum(album)),
				offset,
				size,
			);
			mapping::map_tidal_albums_ref_batch(selected.into_iter().map(|e| e.0), ctx, None)
		}
		_ => {
			let selected = bounded_top_page(
				albums.map(|(album, _)| ByIdAlbum {
					id: album.id,
					album,
				}),
				offset,
				size,
			);
			mapping::map_tidal_albums_ref_batch(selected.into_iter().map(|e| e.album), ctx, None)
		}
	};
	(mapped, Some(count))
}

async fn fetch_paginated_items_with<T, R, F, Fut>(
	items: Vec<T>,
	offset: usize,
	size: usize,
	filtered: bool,
	concurrency: usize,
	fetch: F,
) -> Vec<R>
where
	F: Fn(T) -> Fut,
	Fut: std::future::Future<Output = Option<R>>,
{
	if size == 0 || offset >= items.len() {
		return Vec::new();
	}
	if !filtered {
		let ids = items.into_iter().skip(offset).take(size);
		return crate::util::fetch_concurrently_iter(ids, concurrency, fetch).await;
	}
	fetch_ordered_page(items, offset, size, concurrency, fetch, |_| true).await
}

async fn fetch_ordered_page<T, R, F, Fut>(
	items: Vec<T>,
	offset: usize,
	size: usize,
	concurrency: usize,
	fetch: F,
	mut accept: impl FnMut(&R) -> bool,
) -> Vec<R>
where
	F: Fn(T) -> Fut,
	Fut: std::future::Future<Output = Option<R>>,
{
	let mut collected = Vec::with_capacity(size.min(items.len().saturating_sub(offset)));
	let mut iter = items.into_iter().map(fetch);
	let mut pending = stream::FuturesOrdered::new();
	let mut remaining = offset;
	while collected.len() < size {
		let needed = remaining.saturating_add(size - collected.len());
		let window = concurrency.max(1).min(needed);
		pending.extend(iter.by_ref().take(window.saturating_sub(pending.len())));
		match pending.next().await {
			Some(Some(item)) if !accept(&item) => continue,
			Some(Some(item)) if remaining == 0 => collected.push(item),
			Some(Some(_)) => remaining -= 1,
			Some(None) => continue,
			None => break,
		}
	}

	collected
}

async fn fetch_paginated_visible_albums(
	api: &crate::tidal::api::TidalApi,
	subsonic_ctx: &SubsonicContext,
	album_ids: Vec<i64>,
	offset: usize,
	size: usize,
) -> Vec<Album> {
	let filtered = !subsonic_ctx.visibility.is_empty();
	let albums = fetch_paginated_items_with(
		album_ids,
		offset,
		size,
		filtered,
		25,
		|album_id| async move {
			if !subsonic_ctx.visibility.allows_album_id(album_id) {
				return None;
			}
			let album = api.get_album_arc(album_id).await.ok()?;
			subsonic_ctx
				.visibility
				.allows_album(&album)
				.then_some(album)
		},
	)
	.await;
	mapping::map_tidal_albums_ref_batch(albums, subsonic_ctx, None)
}

pub async fn get_album_list(
	list_query: QsQuery<AlbumListQuery>,
	req: actix_web::HttpRequest,
	manager: web::Data<TidalClientManager>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	if let Some(error) = list_query.music_folder_id.error() {
		return error.customize();
	}
	let size = list_query.size.unwrap_or(10).clamp(0, 500) as usize;
	let offset = list_query.offset.unwrap_or(0).max(0) as u32;
	let current_year = chrono::Utc::now().year();
	let effective_type = if list_query.r#type == "byYear"
		&& by_year_routes_to_newest(list_query.from_year, list_query.to_year, current_year)
	{
		"newest"
	} else {
		list_query.r#type.as_str()
	};
	if effective_type != "starred" || subsonic_ctx.use_favorites {
		api.preload_if_needed();
	}

	tracing::debug!(
		user = %subsonic_ctx.user,
		list_type = %list_query.r#type,
		effective_type,
		from_year = ?list_query.from_year,
		to_year = ?list_query.to_year,
		size,
		offset,
		"Handling getAlbumList"
	);

	let mut subsonic_albums = Vec::new();
	let mut local_ids = None;
	let mut fetched_via_external = false;
	let mut total_count = None;

	if size > 0
		&& matches!(effective_type, "random" | "recent" | "frequent" | "newest")
		&& let Ok(Some(link)) = manager
			.db
			.get_listenbrainz_details(&subsonic_ctx.user)
			.await
	{
		let token = match crate::util::crypto::decrypt_string(&link.listenbrainz_token) {
			Ok(token) => Some(token),
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					error = %error,
					"Failed to decrypt ListenBrainz token"
				);
				None
			}
		};
		let username = link.listenbrainz_username;
		let lb_limit = (size + offset as usize).clamp(20, 1000) as u32;
		let lb_res = LISTENBRAINZ_CLIENT
			.album_list(&username, token.as_deref(), effective_type, lb_limit)
			.await;

		match lb_res {
			Ok(lb_albums) if !lb_albums.is_empty() => {
				tracing::debug!(
					user = %subsonic_ctx.user,
					listenbrainz_user = %username,
					list_type = effective_type,
					fetched = lb_albums.len(),
					"ListenBrainz returned albums for getAlbumList"
				);
				subsonic_albums = releases::page(
					&subsonic_ctx,
					&lb_albums,
					&list_query,
					offset as usize,
					size,
				)
				.await;
				fetched_via_external = !subsonic_albums.is_empty() || offset > 0;
			}
			Ok(_) => {}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					list_type = effective_type,
					error = %error,
					error_debug = ?error,
					"ListenBrainz album list request failed, using local results"
				);
			}
		}
	}

	if !fetched_via_external {
		if effective_type == "byGenre" {
			let Some(genre) = list_query
				.genre
				.as_deref()
				.map(str::trim)
				.filter(|s| !s.is_empty())
			else {
				return SubsonicResponder(SubsonicResponseWrapper::error(10, "Missing genre"))
					.customize();
			};
			let named = api.named_genre(genre);
			let page = map_genre_page(
				offset,
				size,
				subsonic_ctx.visibility.filters_albums(),
				|limit, offset| named.albums(limit, offset),
				|album| subsonic_ctx.visibility.allows_album(album),
				|albums| {
					mapping::map_tidal_albums_ref_batch(
						albums.iter().map(Arc::as_ref),
						&subsonic_ctx,
						None,
					)
				},
			)
			.await;
			let path = named.path().await;
			let categories = named.categories().await;
			if path.contains('/') && !categories.is_empty() {
				return album_list_response(req.path(), Vec::new(), Some(0), &subsonic_ctx).await;
			}
			match page {
				Ok((albums, total)) => {
					total_count = total;
					subsonic_albums = albums;
					let genre = genre_name(path, categories);
					for album in &mut subsonic_albums {
						album.add_genre(genre);
					}
				}
				Err(TidalError::ResourceNotFound(..)) => total_count = Some(0),
				Err(error) => {
					return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error))
						.customize();
				}
			}
		} else if effective_type == "highest" {
			let ids = match manager.db.highest_rated_albums(&subsonic_ctx.user).await {
				Ok(ids) => ids,
				Err(error) => return super::interaction::database_error(error).customize(),
			};
			if !subsonic_ctx.visibility.filters_albums() {
				total_count = Some(ids.len());
			}
			local_ids = Some(ids);
		} else if effective_type == "starred" {
			let ctx_ref = &*subsonic_ctx;
			if subsonic_ctx.use_favorites {
				let album_ids = match manager
					.db
					.get_local_favorite_albums(&subsonic_ctx.user)
					.await
				{
					Ok(ids) => ids,
					Err(error) => {
						tracing::warn!(
							user = %subsonic_ctx.user,
							error = %error,
							"Failed to load local favorite albums for getAlbumList"
						);
						Vec::new()
					}
				};
				let mut parsed_album_ids = Vec::with_capacity(album_ids.len());
				for id_str in album_ids {
					if let Ok(id) = id_str.parse::<i64>() {
						parsed_album_ids.push(id);
					}
				}
				if !ctx_ref.visibility.filters_albums() {
					total_count = Some(parsed_album_ids.len());
				}
				local_ids = Some(parsed_album_ids);
			} else if let Some(user_id) = api.user_id() {
				match visible_page(
					offset,
					size,
					ctx_ref.visibility.filters_albums(),
					|limit, offset| api.get_favorite_albums(user_id, limit, offset),
					|fav| ctx_ref.visibility.allows_album(&fav.item),
				)
				.await
				{
					Ok((favorites, total)) => {
						total_count = total;
						subsonic_albums = super::starred::map_favorite_albums(favorites, ctx_ref);
					}
					Err(error) => {
						tracing::warn!(user = %ctx_ref.user, %error, "Failed to load Tidal favorite albums");
					}
				}
			}
		} else if matches!(effective_type, "recent" | "frequent") {
			let scrobble_limit = size
				.saturating_add(offset as usize)
				.saturating_mul(10)
				.clamp(100, 1000) as i64;
			let frequent = effective_type == "frequent";
			let filtered = !subsonic_ctx.visibility.is_empty();
			let scrobbles = match manager
				.db
				.album_history(&subsonic_ctx.user, frequent, filtered, scrobble_limit)
				.await
			{
				Ok(scrobbles) => scrobbles,
				Err(error) => return super::interaction::database_error(error).customize(),
			};
			if !filtered
				&& scrobbles.len() < scrobble_limit as usize
				&& scrobbles.iter().all(|row| row.track_id.is_none())
			{
				total_count = Some(scrobbles.len());
			}
			if size > 0 {
				local_ids = Some(history_album_ids(&subsonic_ctx, scrobbles, frequent).await);
			}
		} else {
			(subsonic_albums, total_count) = cached_album_page(
				&subsonic_ctx,
				effective_type,
				&list_query,
				offset as usize,
				size,
			);
		}
	}
	let offset = offset as usize;
	let _prefetch = local_ids
		.as_deref()
		.and_then(|ids| ids.get(offset..))
		.and_then(|page| {
			super::enrichment::prime_album_list(&subsonic_ctx, &page[..page.len().min(size)])
		});
	if let Some(ids) = local_ids {
		subsonic_albums =
			fetch_paginated_visible_albums(api, &subsonic_ctx, ids, offset, size).await;
	}
	album_list_response(req.path(), subsonic_albums, total_count, &subsonic_ctx).await
}

async fn album_list_response(
	path: &str,
	album: Vec<Album>,
	total_count: Option<usize>,
	ctx: &SubsonicContext,
) -> actix_web::CustomizeResponder<SubsonicResponder> {
	let mut resp = SubsonicResponseWrapper::ok();
	super::enrichment::remember_albums(ctx, &album);
	let album_list = Some(AlbumList { album });
	if path.contains("getAlbumList2") {
		resp.response.album_list2 = album_list;
	} else {
		resp.response.album_list = album_list;
	}

	resp.enrich(ctx).await;
	let mut response = SubsonicResponder(resp).customize();
	if let Some(total) = total_count {
		response = response.insert_header(("X-Total-Count", total.to_string()));
	}
	response
}

fn ranked_songs(
	ctx: &SubsonicContext,
	tracks: &[Arc<Track>],
	limit: u32,
) -> Vec<super::models::Song> {
	visible_songs(ctx, None, &tracks[..tracks.len().min(limit as usize)])
}

fn visible_songs(
	ctx: &SubsonicContext,
	album: Option<&TidalAlbum>,
	tracks: &[Arc<Track>],
) -> Vec<super::models::Song> {
	let tracks = tracks.iter().map(Arc::as_ref);
	if ctx.visibility.is_empty() {
		return mapping::map_tidal_tracks_ref_batch(tracks, ctx, album);
	}
	mapping::map_tidal_tracks_ref_batch(
		tracks.filter(|track| ctx.visibility.allows_track(track)),
		ctx,
		album,
	)
}

struct AlbumTracks {
	album: Arc<TidalAlbum>,
	tracks: Result<Arc<[Arc<Track>]>, Arc<TidalError>>,
}

async fn album_tracks(
	ctx: &SubsonicContext,
	album_id: i64,
	missing: impl Fn(),
) -> Result<Option<AlbumTracks>, TidalError> {
	let api = &ctx.tidal_api;
	let (album, tracks) = if ctx.visibility.is_empty() {
		api.album_with_track_preview(album_id, |tracks| {
			let Some(tracks) = tracks else {
				return missing();
			};
			if ctx.db.is_none()
				|| tracks.len() <= OPENAPI_PAGE_SIZE as usize
				|| tracks.len() > super::enrichment::MAX_IDS_PER_KIND
			{
				return;
			}
			let (embedded, tail) = tracks.split_at(OPENAPI_PAGE_SIZE as usize);
			let ids = tail
				.iter()
				.map(|track| track.id)
				.filter(|id| !embedded.iter().any(|track| track.id == *id));
			super::enrichment::prime_library(ctx, crate::db::library::ItemKind::Song, ids);
		})
		.await?
	} else {
		let album = api.get_album_arc(album_id).await?;
		if !ctx.visibility.allows_album(&album) {
			return Ok(None);
		}
		(album, api.album_tracks_arc(album_id).await)
	};
	Ok(Some(AlbumTracks { album, tracks }))
}

async fn album_response(
	ctx: &SubsonicContext,
	album_id: i64,
) -> Result<SubsonicResponseWrapper, AppError> {
	let AlbumTracks { album, tracks } = Box::pin(album_tracks(ctx, album_id, || {}))
		.await?
		.ok_or_else(|| AppError::NotFound("Album not found".into()))?;
	let tracks = tracks?;

	let songs = tracks
		.iter()
		.filter(|t| ctx.visibility.allows_track(t))
		.map(|t| t.id)
		.collect();
	Ok(
		super::enrichment::detail(ctx, [songs, vec![album.id], Vec::new()], || {
			let songs = visible_songs(ctx, Some(&album), &tracks);
			let mut result = mapping::map_tidal_album_ref_with_starred(
				&album,
				&ctx.starred_lookup().read(),
				None,
			);
			result.song_count = songs.len() as i32;
			result.duration = songs.iter().map(|song| song.duration).sum();
			result.song = Some(songs);
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.album = Some(result);
			resp
		})
		.await,
	)
}

pub async fn get_album(query: QsQuery<IdQuery>, ctx: web::ReqData<SubsonicContext>) -> ApiResult {
	let Ok(album_id @ 1..) = query.id.parse::<i64>() else {
		return ApiResult(Err(AppError::BadRequest("Invalid album ID".into())));
	};
	let response = album_response(&ctx, album_id);
	tokio::pin!(response);
	ApiResult(tokio::select! {
		biased;
		result = &mut response => result,
		_ = super::enrichment::prime_album(&ctx, album_id) => response.await,
	})
}

async fn artist_with_releases<R, P>(
	artist: impl Future<Output = Result<Arc<TidalArtist>, TidalError>>,
	releases: impl Future<Output = R>,
	prime: impl FnOnce(&R) -> Option<P>,
) -> Result<(Arc<TidalArtist>, R, Option<P>), TidalError> {
	tokio::pin!(artist, releases);
	tokio::select! {
		biased;
		result = &mut artist => Ok((result?, releases.await, None)),
		albums = &mut releases => {
			let prefetch = prime(&albums);
			Ok((artist.await?, albums, prefetch))
		}
	}
}

pub async fn get_artist(
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> ApiResult {
	ApiResult::from_result(
		async move {
			let api = &subsonic_ctx.tidal_api;

			let Ok(artist_id @ 1..) = query.id.parse::<i64>() else {
				return Err(AppError::BadRequest("Invalid artist ID".into()));
			};
			if !subsonic_ctx.visibility.allows_artist_id(artist_id) {
				return Err(AppError::NotFound("Artist not found".into()));
			}
			let (tidal_artist, releases, _prefetch) = Box::pin(artist_with_releases(
				api.get_artist_arc(artist_id),
				discography::releases(&subsonic_ctx, artist_id),
				|albums| {
					super::enrichment::prime_albums(
						&subsonic_ctx,
						albums.iter().map(|album| album.id),
					)
				},
			))
			.await?;
			if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
				return Err(AppError::NotFound("Artist not found".into()));
			}
			let albums = discography::map_releases(&subsonic_ctx, &tidal_artist, &releases);
			super::enrichment::remember_albums(&subsonic_ctx, &albums);

			let starred_lookup = subsonic_ctx.starred_lookup();
			let starred = starred_lookup.read();
			let mut subsonic_artist =
				mapping::map_tidal_artist_ref_with_starred(&tidal_artist, &starred);
			drop(starred);

			subsonic_artist.album_count = albums.len() as i32;
			subsonic_artist.album = Some(albums);

			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.artist = Some(subsonic_artist);
			resp.enrich(&subsonic_ctx).await;
			Ok::<_, AppError>(resp)
		}
		.await,
	)
}

pub async fn get_song(
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> ApiResult {
	ApiResult::from_result(
		async move {
			let api = &subsonic_ctx.tidal_api;

			let track_id = query
				.id
				.parse::<i64>()
				.map_err(|_| AppError::BadRequest("Invalid track ID".into()))?;

			let track = api.get_track_arc(track_id).await?;
			if !subsonic_ctx.visibility.allows_track(&track) {
				return Err(AppError::NotFound("Song not found".into()));
			}

			Ok::<_, AppError>(
				super::enrichment::detail(
					&subsonic_ctx,
					[vec![track.id], Vec::new(), Vec::new()],
					|| {
						let mut resp = SubsonicResponseWrapper::ok();
						resp.response.song = Some(mapping::map_tidal_track_ref_with_starred(
							&track,
							&subsonic_ctx.starred_lookup().read(),
							None,
							None,
						));
						resp
					},
				)
				.await,
			)
		}
		.await,
	)
}

fn directory_starred(ctx: &SubsonicContext, id: i64) -> Option<String> {
	ctx.starred_lookup()
		.read()
		.get(id)
		.map(|date| mapping::format_date(Some(date)))
		.filter(|date| !date.is_empty())
}

fn directory_album_missing(error: &TidalError, missing: &Notify) -> bool {
	if !matches!(
		error,
		TidalError::ResourceNotFound(..) | TidalError::ApiError(404, _)
	) {
		return false;
	}
	missing.notify_waiters();
	true
}

pub async fn get_music_directory(
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;

	if query.id == "1" {
		let mut artists: Vec<_> = ARTIST_CACHE
			.iter()
			.filter(|entry| subsonic_ctx.visibility.allows_artist(&entry.1))
			.map(|(_, artist)| artist)
			.collect();
		artists.sort_unstable_by(|a, b| a.name.cmp(&b.name));

		let mut children = Vec::with_capacity(artists.len());
		{
			let starred_lookup = subsonic_ctx.starred_lookup();
			let starred = starred_lookup.read();
			for tidal_artist in artists {
				let artist = mapping::map_tidal_artist_ref_with_starred(&tidal_artist, &starred);
				children.push(Child::from_artist(artist, Cow::Borrowed("1")));
			}
		}

		let mut resp = SubsonicResponseWrapper::ok();
		resp.response.directory = Some(Directory {
			id: Cow::Borrowed("1"),
			parent: None,
			name: Cow::Borrowed("Tidal"),
			child: Some(children),
			..Directory::default()
		});
		resp.enrich(&subsonic_ctx).await;
		return SubsonicResponder(resp);
	}

	if let Ok(num_id) = query.id.parse::<i64>() {
		let folder_id = query.0.id;
		let hint = Notify::new();
		let missing = Notify::new();
		let confirm_artist = missing.notified();
		let start_releases = missing.notified();
		let artist = async {
			if !subsonic_ctx.visibility.allows_artist_id(num_id) {
				return None;
			}
			if subsonic_ctx.visibility.is_empty() {
				Some(
					artist_with_releases(
						api.get_artist_arc_when(num_id, confirm_artist),
						async {
							start_releases.await;
							discography::releases(&subsonic_ctx, num_id).await
						},
						|albums| {
							super::enrichment::prime_albums(
								&subsonic_ctx,
								albums.iter().map(|album| album.id),
							)
						},
					)
					.await,
				)
			} else {
				match api.get_artist_arc(num_id).await {
					Ok(artist) if subsonic_ctx.visibility.allows_artist(&artist) => {
						let releases = discography::releases(&subsonic_ctx, artist.id).await;
						Some(Ok((artist, releases, None)))
					}
					Ok(_) => None,
					Err(error) => Some(Err(error)),
				}
			}
		};
		let target = match prefer_album(
			album_tracks(&subsonic_ctx, num_id, || {
				if num_id > 0 {
					hint.notify_one();
				}
			}),
			&hint,
			Box::pin(artist),
			|error| directory_album_missing(error, &missing),
		)
		.await
		{
			Ok(Either::Left(Some(album))) => Either::Left(album),
			Ok(Either::Right(Some(artist))) => Either::Right(artist),
			Ok(_) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					70,
					"Directory not found",
				));
			}
			Err(error) => {
				return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
			}
		};
		if let Either::Left(AlbumTracks {
			album: tidal_album,
			tracks,
		}) = target
		{
			let tracks = match tracks {
				Ok(tracks) => tracks,
				Err(error) => {
					return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
				}
			};
			let songs = visible_songs(&subsonic_ctx, Some(&tidal_album), &tracks);
			let children: Vec<_> = songs
				.into_iter()
				.map(|song| Child::from_song(song, &folder_id))
				.collect();
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.directory = Some(Directory {
				id: Cow::Owned(folder_id),
				parent: album_artist(&tidal_album)
					.filter(|artist| artist.id > 0)
					.map(|artist| Cow::Owned(artist.id.to_string())),
				name: Cow::Owned(tidal_album.title.clone()),
				cover_art: tidal_album.cover.clone(),
				song_count: Some(children.len()),
				starred: directory_starred(&subsonic_ctx, num_id),
				child: Some(children),
				..Directory::default()
			});
			resp.enrich(&subsonic_ctx).await;
			return SubsonicResponder(resp);
		}

		if let Either::Right(Ok((tidal_artist, releases, _prefetch))) = target {
			let albums = discography::map_releases(&subsonic_ctx, &tidal_artist, &releases);
			let children: Vec<_> = albums
				.into_iter()
				.map(|album| Child::from_album(album, &folder_id))
				.collect();
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.directory = Some(Directory {
				id: Cow::Owned(folder_id),
				parent: Some(Cow::Borrowed("1")),
				name: Cow::Owned(tidal_artist.name.clone()),
				cover_art: tidal_artist
					.picture
					.as_ref()
					.or(tidal_artist.selected_album_cover_fallback.as_ref())
					.cloned(),
				album_count: Some(children.len()),
				starred: directory_starred(&subsonic_ctx, num_id),
				child: Some(children),
				..Directory::default()
			});
			resp.enrich(&subsonic_ctx).await;
			return SubsonicResponder(resp);
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::error(70, "Folder not found"))
}

pub async fn get_internet_radio_stations() -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.internet_radio_stations = Some(InternetRadioStations {
		internet_radio_station: Some(vec![]),
	});
	SubsonicResponder(resp)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::api::resolve_genre_path;
	use actix_web::body::to_bytes;
	use actix_web::test::TestRequest;

	#[tokio::test]
	async fn album_info_uses_the_resolved_review_and_skips_hidden_albums() {
		let review =
			async |id: i64| Some(Arc::<str>::from(if id == 9 { "resolved" } else { "alias" }));
		let album = || {
			std::future::ready(Ok(Arc::new(TidalAlbum {
				id: 9,
				..Default::default()
			})))
		};
		let info = reviewed_album(&VisibilityPolicy::default(), 8, album(), review)
			.await
			.expect("lookup")
			.expect("visible album");
		assert_eq!(info.notes.as_deref(), Some("resolved"));
		let hidden = reviewed_album(
			&VisibilityPolicy::new([], [9], []),
			8,
			album(),
			async |_| panic!("unexpected review for hidden album"),
		)
		.await
		.expect("lookup");
		assert!(hidden.is_none());
	}

	#[tokio::test]
	async fn releases_prime_metadata_while_the_artist_is_still_pending() {
		let primed = Notify::new();
		let lookup = artist_with_releases(
			async {
				primed.notified().await;
				Ok(Arc::new(TidalArtist {
					id: 9,
					..Default::default()
				}))
			},
			async { [31, 42] },
			|ids| {
				assert_eq!(ids, &[31, 42]);
				primed.notify_one();
				Some(7)
			},
		);
		let (artist, releases, held) = tokio::time::timeout(Duration::from_secs(1), lookup)
			.await
			.expect("metadata overlapped the artist read")
			.expect("artist");
		assert_eq!(artist.id, 9);
		assert_eq!(releases, [31, 42]);
		assert_eq!(held, Some(7));
	}

	#[tokio::test]
	async fn directory_hint_only_publishes_an_artist_after_an_album_miss() {
		for (hinted, result) in [
			(
				false,
				Err(TidalError::ResourceNotFound("album".into(), "9".into())),
			),
			(true, Err(TidalError::ApiError(404, String::new()))),
			(true, Err(TidalError::RateLimit)),
			(true, Ok(9)),
		] {
			let hint = Notify::new();
			let started = Notify::new();
			let missing = Notify::new();
			let publish = missing.notified();
			let releases = missing.notified();
			let fallback = matches!(
				result,
				Err(TidalError::ResourceNotFound(..) | TidalError::ApiError(404, _))
			);
			let lookup = prefer_album(
				async {
					if hinted {
						hint.notify_one();
						started.notified().await;
					}
					result
				},
				&hint,
				async {
					started.notify_one();
					tokio::join!(publish, releases);
					assert!(fallback);
				},
				|error| directory_album_missing(error, &missing),
			);
			let target = tokio::time::timeout(Duration::from_secs(1), lookup)
				.await
				.expect("directory lookup completed");
			if fallback {
				assert!(matches!(target, Ok(Either::Right(()))));
			} else {
				assert!(matches!(
					target,
					Ok(Either::Left(9)) | Err(TidalError::RateLimit)
				));
			}
		}
	}

	#[tokio::test]
	async fn album_alias_waits_for_a_hint_and_never_overrides_a_direct_result() {
		let hint = Notify::new();
		let direct = prefer_album(
			async {
				tokio::task::yield_now().await;
				Ok(1)
			},
			&hint,
			async { panic!("direct lookup started an alias") },
			|_| true,
		)
		.await;
		assert!(matches!(direct, Ok(Either::Left(1))));

		for result in [
			Ok(1),
			Err(TidalError::RateLimit),
			Err(TidalError::ResourceNotFound("album".into(), "1".into())),
		] {
			let started = Notify::new();
			let expected = result.is_ok();
			let missing = matches!(result, Err(TidalError::ResourceNotFound(..)));
			let lookup = prefer_album(
				async {
					hint.notify_one();
					started.notified().await;
					result
				},
				&hint,
				async {
					started.notify_one();
					2
				},
				|e| matches!(e, TidalError::ResourceNotFound(..)),
			);
			let resolved = tokio::time::timeout(Duration::from_secs(1), lookup)
				.await
				.expect("alias overlapped");
			if expected {
				assert!(matches!(resolved, Ok(Either::Left(1))));
			} else if missing {
				assert!(matches!(resolved, Ok(Either::Right(2))));
			} else {
				assert!(matches!(resolved, Err(TidalError::RateLimit)));
			}
		}
	}

	#[test]
	fn music_folder_filters_validate_every_requested_id() {
		for qs in ["", "musicFolderId=1", "musicFolderId=1&musicFolderId=1"] {
			let query: LibraryQuery = serde_qs::from_str(qs).expect("valid folder query");
			assert!(query.music_folder_id.error().is_none(), "{qs}");
		}
		for qs in [
			"musicFolderId=2",
			"musicFolderId=1&musicFolderId=2",
			"musicFolderId=1,2",
			"musicFolderId=invalid",
		] {
			let query: LibraryQuery = serde_qs::from_str(qs).expect("parse folder query");
			let error = query.music_folder_id.error().expect("invalid folder");
			assert_eq!(error.0.response.error.expect("Subsonic error").code, 70);
		}
		let query: AlbumListQuery = serde_qs::from_str("type=byGenre&genre=Soul&musicFolderId=2")
			.expect("parse album list");
		assert_eq!(query.r#type, "byGenre");
		assert!(query.music_folder_id.error().is_some());
	}

	#[test]
	fn index_revision_is_stable_until_visible_metadata_changes() {
		let artist = TidalArtist {
			id: 91,
			name: "The Bees".to_owned(),
			..Default::default()
		};
		let guard = crate::api::subsonic::middleware::StarredGuard::empty();
		let mut indexes = [Index {
			name: Cow::Borrowed("B"),
			artist: vec![mapping::map_tidal_artist_ref_with_starred(&artist, &guard)],
		}];
		let user = "index-revision-test";
		let first = index_last_modified(user, &indexes);
		assert_eq!(index_last_modified(user, &indexes), first);
		indexes[0].artist[0].starred = Some("2026-11-01".to_owned());
		let next = index_last_modified(user, &indexes);
		assert!(next > first);
		assert_eq!(index_last_modified(user, &indexes), next);
		indexes[0].artist[0].stats.user_rating = Some(4);
		let rated = index_last_modified(user, &indexes);
		assert!(rated > next);
		indexes[0].artist[0].stats.average_rating = Some(3.5);
		let averaged = index_last_modified(user, &indexes);
		assert!(averaged > rated);
		assert_eq!(index_last_modified(user, &indexes), averaged);
		assert!(index_last_modified(user, &[]) > averaged);
	}

	#[test]
	fn random_filter_checks_release_year_on_track_and_album() {
		let query: RandomSongsQuery =
			serde_qs::from_str("fromYear=2022&toYear=2020").expect("year range");
		let mut track = Track::default();
		assert!(!query.matches_year(&track));
		track.album.release_date = Some("2020-10-01".into());
		assert!(query.matches_year(&track));
		track.release_date = Some("2023-05-12".into());
		assert!(!query.matches_year(&track));
		track.release_date = Some("2022".into());
		assert!(query.matches_year(&track));
	}

	#[tokio::test]
	async fn genre_pages_borrow_results_and_apply_each_clients_visibility() {
		let page = Arc::new(SearchResultItems {
			items: (1..=6).map(Arc::new).collect(),
			limit: Some(6),
			offset: Some(0),
			total_number_of_items: Some(6),
		});
		let fetch = |_, _| std::future::ready(Ok(Arc::clone(&page)));
		let (items, total) = map_genre_page(
			1,
			2,
			true,
			fetch,
			|id| id % 2 == 0,
			|items| items.iter().map(|item| **item).collect::<Vec<_>>(),
		)
		.await
		.expect("filtered genre page");
		assert_eq!(items, [4, 6]);
		assert_eq!(total, Some(3));
		let (ptr, total) = map_genre_page(0, 6, false, fetch, |_| true, |items| items.as_ptr())
			.await
			.expect("unfiltered genre page");
		assert_eq!(ptr, page.items.as_ptr());
		assert_eq!(total, Some(6));
	}

	#[tokio::test]
	async fn visible_page_stops_after_filling_a_filtered_page() {
		let mut calls = Vec::new();
		let (page, total) = visible_page(
			2,
			1,
			true,
			|limit, offset| {
				calls.push((limit, offset));
				async move {
					Ok(SearchResultItems {
						items: (offset..offset + 4).collect(),
						limit: Some(4),
						offset: Some(offset as i32),
						total_number_of_items: Some(50_000),
					})
				}
			},
			|n| n % 2 == 1,
		)
		.await
		.expect("filtered page");
		assert_eq!(page, [5]);
		assert_eq!(total, None);
		assert_eq!(calls.len(), 2);
		assert_eq!(calls[0].1, 0);
		assert_eq!(calls[1].1, 4);
		assert!(calls[0].0 < 500);
	}

	#[tokio::test]
	async fn visible_page_counts_only_visible_items_when_exhausted() {
		let mut calls = 0;
		let (page, total) = visible_page(
			5,
			1,
			true,
			|_, offset| {
				calls += 1;
				async move {
					Ok(SearchResultItems {
						items: (offset..(offset + 4).min(6)).collect(),
						limit: Some(4),
						offset: Some(offset as i32),
						total_number_of_items: None,
					})
				}
			},
			|n| n % 2 == 0,
		)
		.await
		.expect("exhausted page");
		assert!(page.is_empty());
		assert_eq!(total, Some(3));
		assert_eq!(calls, 2);
	}

	#[tokio::test]
	async fn visible_page_filters_before_applying_client_offsets() {
		let fetch = |limit: u32, offset: u32| async move {
			Ok(SearchResultItems {
				items: (offset..(offset + limit).min(12)).collect(),
				limit: Some(limit as i32),
				offset: Some(offset as i32),
				total_number_of_items: Some(12),
			})
		};
		let (items, total) = visible_page(1, 2, true, fetch, |n| n % 3 == 0)
			.await
			.expect("filtered page");
		assert_eq!(items, [3, 6]);
		assert_eq!(total, Some(4));
		let (items, total) = visible_page(9, 5, false, fetch, |_| true)
			.await
			.expect("last page");
		assert_eq!(items, [9, 10, 11]);
		assert_eq!(total, Some(12));
	}

	fn test_context() -> SubsonicContext {
		context_with_visibility(VisibilityPolicy::default())
	}

	fn context_with_visibility(visibility: VisibilityPolicy) -> SubsonicContext {
		use crate::api::subsonic::middleware::SubsonicContextInner;
		use crate::tidal::session::{Session, SessionOptions};
		SubsonicContext::new(SubsonicContextInner {
			db: None,
			user: "empty-test".to_owned(),
			format: "json",
			tidal_api: crate::tidal::api::TidalApi::new(
				Arc::new(Session::new(SessionOptions::default(), None)),
				false,
			),
			use_playlists: false,
			use_favorites: false,
			use_event_batch: false,
			visibility,
		})
	}

	#[tokio::test]
	async fn shared_album_tracks_preserve_order_and_profile_visibility() {
		let album = TidalAlbum {
			id: 914100,
			..Default::default()
		};
		let track = |id| {
			Arc::new(Track {
				id,
				album: album.clone(),
				..Default::default()
			})
		};
		let a = track(914102);
		let tracks = [Arc::clone(&a), track(914101), a];
		let restricted = context_with_visibility(VisibilityPolicy::new([], [], [914102]));
		let visible = visible_songs(&restricted, Some(&album), &tracks);
		assert_eq!(visible.len(), 1);
		assert_eq!(visible[0].id, "914101");
		let full = visible_songs(&test_context(), Some(&album), &tracks);
		assert_eq!(
			full.iter().map(|song| song.id.as_str()).collect::<Vec<_>>(),
			["914102", "914101", "914102"]
		);
	}

	#[tokio::test]
	async fn shared_rankings_respect_requested_prefix_before_visibility_filtering() {
		let tracks = [914110, 914111, 914112].map(|id| {
			Arc::new(Track {
				id,
				..Default::default()
			})
		});
		let restricted = context_with_visibility(VisibilityPolicy::new([], [], [914110]));
		let songs = ranked_songs(&restricted, &tracks, 2);
		assert_eq!(songs.len(), 1);
		assert_eq!(songs[0].id, "914111");
		let full = test_context();
		assert!(ranked_songs(&full, &tracks, 0).is_empty());
		assert_eq!(ranked_songs(&full, &tracks, 1)[0].id, "914110");
		assert_eq!(ranked_songs(&full, &tracks, 20).len(), 3);
	}

	#[tokio::test]
	async fn recommendation_seeds_respect_parent_blocks_even_on_a_cache_miss() {
		let visibility = VisibilityPolicy::new([20], [30], [40]);
		let unexpected = || std::future::ready(Err(TidalError::RateLimit));
		assert!(
			is_track_seed(&VisibilityPolicy::default(), 1, unexpected())
				.await
				.expect("unfiltered")
		);
		assert!(matches!(
			is_track_seed(&visibility, 40, unexpected()).await,
			Err(TidalError::ResourceNotFound(..))
		));
		for (artist, album) in [(20, 10), (10, 30)] {
			let track = Track {
				id: 1,
				artist: TidalArtist {
					id: artist,
					..Default::default()
				},
				album: TidalAlbum {
					id: album,
					..Default::default()
				},
				..Default::default()
			};
			assert!(matches!(
				is_track_seed(&visibility, 1, async { Ok(Arc::new(track)) }).await,
				Err(TidalError::ResourceNotFound(..))
			));
		}
		let missing = async { Err(TidalError::ResourceNotFound("track".into(), "1".into())) };
		assert!(
			!is_track_seed(&visibility, 1, missing)
				.await
				.expect("album/artist fallback")
		);
		assert!(matches!(
			is_track_seed(&visibility, 1, unexpected()).await,
			Err(TidalError::RateLimit)
		));
	}

	#[actix_web::test]
	async fn zero_count_responses_use_the_requested_wrapper_without_accessing_tidal() {
		use actix_web::{App, HttpMessage, dev::Service, test};
		let context = test_context();
		let app = test::init_service(
			App::new()
				.wrap_fn(move |req, service| {
					req.extensions_mut().insert(context.clone());
					service.call(req)
				})
				.route("/getSimilarSongs", web::get().to(get_similar_songs))
				.route("/getSimilarSongs2.view", web::get().to(get_similar_songs))
				.route("/getTopSongs", web::get().to(get_top_songs))
				.route("/getRandomSongs", web::get().to(get_random_songs))
				.route("/getSongsByGenre", web::get().to(get_songs_by_genre)),
		)
		.await;
		for (path, key) in [
			("/getSimilarSongs?id=1&count=0", "similarSongs"),
			("/getSimilarSongs2.view?id=1&count=0", "similarSongs2"),
			("/getTopSongs?id=1&count=0", "topSongs"),
			("/getTopSongs?artist=Artist&count=0", "topSongs"),
			("/getTopSongs?artistId=1&count=-1", "topSongs"),
			("/getRandomSongs?size=0&genre=Jazz", "randomSongs"),
			("/getSongsByGenre?count=0", "songsByGenre"),
		] {
			let req = test::TestRequest::get().uri(path).to_request();
			let body: serde_json::Value = test::call_and_read_body_json(&app, req).await;
			let response = &body["subsonic-response"];
			assert_eq!(response["status"], "ok", "{path} {body}");
			assert_eq!(response[key]["song"], serde_json::json!([]), "{path}");
		}
		for path in [
			"/getTopSongs?id=invalid",
			"/getTopSongs?artistId=0",
			"/getSimilarSongs?id=-1",
		] {
			let req = test::TestRequest::get().uri(path).to_request();
			let body: serde_json::Value = test::call_and_read_body_json(&app, req).await;
			assert_eq!(body["subsonic-response"]["error"]["code"], 70, "{path}");
		}
	}

	#[actix_web::test]
	async fn both_album_list_wrappers_report_known_totals_even_on_empty_pages() {
		let ctx = test_context();
		for (path, key) in [
			("/rest/getAlbumList?f=json", "albumList"),
			("/rest/getAlbumList2.view?f=json", "albumList2"),
		] {
			let req = TestRequest::get().uri(path).to_http_request();
			let resp = album_list_response(req.path(), vec![], Some(28), &ctx)
				.await
				.respond_to(&req);
			assert_eq!(
				resp.headers().get("X-Total-Count").expect("total header"),
				"28"
			);
			let body = to_bytes(resp.into_body())
				.await
				.expect("album list response");
			let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
			assert_eq!(
				json["subsonic-response"][key]["album"],
				serde_json::json!([])
			);
			let unknown = album_list_response(req.path(), vec![], None, &ctx)
				.await
				.respond_to(&req);
			assert!(!unknown.headers().contains_key("X-Total-Count"));
		}
	}

	#[actix_web::test]
	async fn directory_metadata_uses_xml_attributes() {
		let mut resp = SubsonicResponseWrapper::ok();
		resp.response.directory = Some(Directory {
			id: "42".into(),
			name: "Album".into(),
			parent: Some("13".into()),
			cover_art: Some("cover".into()),
			starred: Some("2026-01-01T00:00:00Z".into()),
			song_count: Some(4),
			..Directory::default()
		});
		let req = TestRequest::get()
			.uri("/rest/getMusicDirectory?f=xml")
			.to_http_request();
		let response = SubsonicResponder(resp).respond_to(&req);
		let body = to_bytes(response.into_body())
			.await
			.expect("directory response");
		let xml = std::str::from_utf8(&body).expect("utf8");
		assert!(xml.contains(r#"parent="13""#));
		assert!(xml.contains(r#"songCount="4""#));
		assert!(xml.contains(r#"coverArt="cover""#));
		assert!(xml.contains(r#"starred="2026-01-01T00:00:00Z""#));
		assert!(!xml.contains("albumCount"));
	}

	#[actix_web::test]
	async fn test_get_music_folders_response() {
		let req = TestRequest::get()
			.uri("/rest/getMusicFolders")
			.to_http_request();
		let resp = get_music_folders().await.respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap_or_default();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.contains("<musicFolders>"));
		assert!(body_str.contains("name=\"Tidal\""));
	}

	#[actix_web::test]
	async fn test_get_internet_radio_stations_response() {
		let req = TestRequest::get()
			.uri("/rest/getInternetRadioStations")
			.to_http_request();
		let resp = get_internet_radio_stations().await.respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap_or_default();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.contains("<internetRadioStations"));
	}

	#[test]
	fn test_by_year_routes_to_newest() {
		assert!(by_year_routes_to_newest(None, None, 2026));
		assert!(by_year_routes_to_newest(Some(2026), None, 2026));
		assert!(!by_year_routes_to_newest(None, Some(2026), 2026));
		assert!(by_year_routes_to_newest(Some(2026), Some(2026), 2026));
		assert!(by_year_routes_to_newest(Some(2026), Some(0), 2026));
		assert!(by_year_routes_to_newest(Some(2027), Some(2027), 2026));

		assert!(!by_year_routes_to_newest(Some(2025), None, 2026));
		assert!(!by_year_routes_to_newest(None, Some(2025), 2026));
		assert!(!by_year_routes_to_newest(Some(2020), Some(2025), 2026));
		assert!(!by_year_routes_to_newest(Some(2026), Some(2020), 2026));
	}

	#[test]
	fn test_album_matches_year_filter() {
		assert!(album_matches_year_filter(
			Some(2022),
			Some(2020),
			Some(2025)
		));
		assert!(album_matches_year_filter(
			Some(2022),
			Some(2025),
			Some(2020)
		));
		assert!(!album_matches_year_filter(
			Some(2019),
			Some(2025),
			Some(2020)
		));
		assert!(!album_matches_year_filter(
			Some(2026),
			Some(2025),
			Some(2020)
		));
		assert!(album_matches_year_filter(Some(2023), Some(2020), None));
		assert!(!album_matches_year_filter(Some(2019), Some(2020), None));
		assert!(album_matches_year_filter(Some(2020), None, Some(2020)));
		assert!(!album_matches_year_filter(Some(2021), None, Some(2020)));
		assert!(!album_matches_year_filter(None, Some(2020), Some(2025)));
	}

	#[test]
	fn test_sort_albums_alphabetical_by_name_and_artist() {
		use crate::tidal::models::entities::{Album as TidalAlbum, Artist as TidalArtist};

		let make_album =
			|id: i64, title: &str, artist_name: Option<&str>, artists: Option<&[&str]>| {
				TidalAlbum {
					id,
					title: title.to_string(),
					artist: artist_name.map(|name| TidalArtist {
						id: id * 10,
						name: name.to_string(),
						..Default::default()
					}),
					artists: artists.map(|names| {
						names
							.iter()
							.enumerate()
							.map(|(i, name)| TidalArtist {
								id: id * 10 + i as i64,
								name: (*name).to_string(),
								..Default::default()
							})
							.collect()
					}),
					..Default::default()
				}
			};

		let mut by_name = vec![
			make_album(1, "zebra", Some("Beta"), None),
			make_album(2, "Alpha", Some("Zeta"), None),
			make_album(3, "beta", Some("alpha"), None),
			make_album(4, "ALPHA", Some("Gamma"), None),
		];
		sort_albums_alphabetical_by_name(&mut by_name);
		let by_name_ids: Vec<i64> = by_name.iter().map(|a| a.id).collect();
		assert_eq!(by_name_ids, vec![2, 4, 3, 1]);

		let bounded_by_name: Vec<i64> = bounded_top_page(
			by_name
				.into_iter()
				.rev()
				.map(|a| AlphaByNameAlbum(Arc::new(a))),
			1,
			2,
		)
		.into_iter()
		.map(|a| a.0.id)
		.collect();
		assert_eq!(bounded_by_name, vec![4, 3]);

		let mut by_artist = vec![
			make_album(1, "Second", Some("daft punk"), None),
			make_album(2, "First", Some("Daft Punk"), None),
			make_album(3, "Solo", None, Some(&["Aphex Twin"])),
			make_album(4, "Last", Some("Radiohead"), None),
		];
		sort_albums_alphabetical_by_artist(&mut by_artist);
		let by_artist_ids: Vec<i64> = by_artist.iter().map(|a| a.id).collect();
		assert_eq!(by_artist_ids, vec![3, 2, 1, 4]);

		let bounded_by_artist: Vec<i64> = bounded_top_page(
			by_artist
				.into_iter()
				.rev()
				.map(|a| AlphaByArtistAlbum(Arc::new(a))),
			1,
			2,
		)
		.into_iter()
		.map(|a| a.0.id)
		.collect();
		assert_eq!(bounded_by_artist, vec![2, 1]);
	}

	#[test]
	fn test_bounded_top_page_newest_and_by_year_ordering() {
		let make_album = |id: i64, release_date: Option<&str>| {
			Arc::new(TidalAlbum {
				id,
				release_date: release_date.map(str::to_string),
				..Default::default()
			})
		};

		let newest_input = vec![
			NewestAlbum {
				id: 1,
				album: make_album(1, Some("2020-01-01")),
			},
			NewestAlbum {
				id: 2,
				album: make_album(2, Some("2024-05-01")),
			},
			NewestAlbum {
				id: 3,
				album: make_album(3, Some("2024-05-01")),
			},
			NewestAlbum {
				id: 4,
				album: make_album(4, Some("2022-03-10")),
			},
		];
		let newest_ids: Vec<i64> = bounded_top_page(newest_input, 0, 3)
			.into_iter()
			.map(|e| e.id)
			.collect();
		assert_eq!(newest_ids, vec![2, 3, 4]);

		let desc_year_input = vec![
			ByYearAlbum {
				year: 2020,
				descending: true,
				id: 1,
				album: make_album(1, Some("2020-01-01")),
			},
			ByYearAlbum {
				year: 2023,
				descending: true,
				id: 5,
				album: make_album(5, Some("2023-01-01")),
			},
			ByYearAlbum {
				year: 2023,
				descending: true,
				id: 2,
				album: make_album(2, Some("2023-01-01")),
			},
		];
		let desc_ids: Vec<i64> = bounded_top_page(desc_year_input, 0, 2)
			.into_iter()
			.map(|e| e.id)
			.collect();
		assert_eq!(desc_ids, vec![2, 5]);
	}

	#[tokio::test]
	async fn history_checks_stored_ids_locally_and_resolves_missing_albums() {
		let ctx = context_with_visibility(VisibilityPolicy::new([], [815], [914163]));
		let row = |id: &str, album_id, play_count| crate::db::library::AlbumHistory {
			album_id,
			track_id: Some(id.to_owned()),
			play_count,
			played_at: chrono::Utc::now(),
		};
		TRACK_CACHE.insert(
			914164,
			Arc::new(Track {
				id: 914164,
				album: TidalAlbum {
					id: 816,
					..Default::default()
				},
				..Default::default()
			}),
		);
		let rows = vec![
			row("914161", Some(814), 4),
			row("914162", Some(815), 10),
			row("914163", Some(814), 10),
			row("914164", None, 3),
			row("914164", Some(0), 2),
			row("invalid", Some(817), 20),
			row("-1", Some(818), 20),
			row("0", Some(819), 20),
		];
		let albums = history_album_ids(&ctx, rows, true).await;
		TRACK_CACHE.invalidate(&914164);
		assert_eq!(albums, [816, 814]);
	}

	#[tokio::test]
	async fn history_checks_guest_artists_even_with_stored_album_ids() {
		let ctx = context_with_visibility(VisibilityPolicy::new([940], [], []));
		TRACK_CACHE.insert(
			914165,
			Arc::new(Track {
				id: 914165,
				artists: vec![TidalArtist {
					id: 940,
					..Default::default()
				}],
				album: TidalAlbum {
					id: 820,
					..Default::default()
				},
				..Default::default()
			}),
		);
		let row = crate::db::library::AlbumHistory {
			album_id: Some(820),
			track_id: Some("914165".into()),
			play_count: 2,
			played_at: chrono::Utc::now(),
		};
		let albums = history_album_ids(&ctx, vec![row], false).await;
		TRACK_CACHE.invalidate(&914165);
		assert!(albums.is_empty());
	}

	#[test]
	fn history_combines_legacy_plays_and_ranks_albums_by_frequency_or_recency() {
		let now = chrono::Utc::now();
		let older = now - chrono::Duration::minutes(1);
		let plays = || {
			vec![
				(7, 1, older),
				(8, 2, now),
				(7, 2, older),
				(6, 2, older),
				(-1, 9, now),
			]
		};
		assert_eq!(rank_history(plays(), true), [7, 8, 6]);
		assert_eq!(rank_history(plays(), false), [8, 6, 7]);
	}

	#[test]
	fn by_genre_accepts_catalog_labels_and_preserves_exact_paths() {
		let query: AlbumListQuery =
			serde_qs::from_str("genre=Hip%20Hop%2FRap&offset=0&size=20&type=byGenre")
				.expect("album list query");
		let genre = query.genre.as_deref().expect("genre");
		let categories = [
			Category {
				name: "Hip Hop / Rap".into(),
				path: "HipHop".into(),
				..Default::default()
			},
			Category {
				name: "R&B / Soul".into(),
				path: "RnB".into(),
				..Default::default()
			},
		];
		assert_eq!(resolve_genre_path(genre, &categories), "HipHop");
		assert_eq!(resolve_genre_path("hip-hop/rap", &categories), "HipHop");
		assert_eq!(resolve_genre_path("R&B/Soul", &categories), "RnB");
		assert_eq!(resolve_genre_path("RnB", &categories), "RnB");
		assert_eq!(resolve_genre_path("../HipHop", &categories), "../HipHop");
	}

	#[test]
	fn test_resolve_genre_path_matches_name_path_and_fallbacks() {
		use crate::tidal::models::entities::Category;

		let categories = vec![
			Category {
				id: "1".to_string(),
				name: "Indie / Rock".to_string(),
				path: "indie-rock".to_string(),
				image: None,
				..Category::default()
			},
			Category {
				id: "2".to_string(),
				name: "Hip Hop / Rap".to_string(),
				path: "hip-hop-rap".to_string(),
				image: None,
				..Category::default()
			},
			Category {
				id: "3".to_string(),
				name: "Empty Path".to_string(),
				path: "   ".to_string(),
				image: None,
				..Category::default()
			},
		];

		assert_eq!(
			resolve_genre_path("Indie / Rock", &categories),
			"indie-rock"
		);
		assert_eq!(
			resolve_genre_path("Hip Hop / Rap", &categories),
			"hip-hop-rap"
		);

		assert_eq!(
			resolve_genre_path("  indie / rock  ", &categories),
			"indie-rock"
		);
		assert_eq!(
			resolve_genre_path("HIP HOP / RAP", &categories),
			"hip-hop-rap"
		);

		assert_eq!(resolve_genre_path("indie-rock", &categories), "indie-rock");
		assert_eq!(
			resolve_genre_path("HIP-HOP-RAP", &categories),
			"hip-hop-rap"
		);

		assert_eq!(resolve_genre_path("Empty Path", &categories), "Empty Path");

		assert_eq!(
			resolve_genre_path("  Synthwave  ", &categories),
			"Synthwave"
		);
		assert_eq!(resolve_genre_path("Pop", &[]), "Pop");
		assert_eq!(resolve_genre_path("   ", &categories), "");
	}

	#[test]
	fn test_pick_random_genre_path_skips_blank_and_falls_back_to_pop() {
		use crate::tidal::models::entities::Category;

		let mut rng = rand::rng();
		assert_eq!(pick_random_genre_path(&[], &mut rng), "Pop");

		let blank_only = vec![Category {
			id: "1".to_string(),
			name: "Blank".to_string(),
			path: "   ".to_string(),
			image: None,
			..Category::default()
		}];
		assert_eq!(pick_random_genre_path(&blank_only, &mut rng), "Pop");

		let mixed = vec![
			Category {
				id: "1".to_string(),
				name: "Blank".to_string(),
				path: "".to_string(),
				image: None,
				..Category::default()
			},
			Category {
				id: "2".to_string(),
				name: "Indie / Rock".to_string(),
				path: "indie-rock".to_string(),
				image: None,
				..Category::default()
			},
			Category {
				id: "3".to_string(),
				name: "Jazz".to_string(),
				path: "jazz".to_string(),
				image: None,
				..Category::default()
			},
		];
		for _ in 0..20 {
			let picked = pick_random_genre_path(&mixed, &mut rng);
			assert!(picked == "indie-rock" || picked == "jazz");
		}
	}

	#[tokio::test]
	async fn artist_info_starts_details_during_resolution_and_uses_canonical_ids() {
		let started = std::cell::Cell::new(false);
		let (artist, details) = resolve_artist(
			&VisibilityPolicy::default(),
			11,
			async |id| {
				tokio::task::yield_now().await;
				assert!(started.get());
				Ok(Arc::new(TidalArtist {
					id: id + 1,
					..Default::default()
				}))
			},
			async { panic!("unexpected alias") },
			async |id| {
				started.set(true);
				id
			},
		)
		.await
		.expect("artist");
		assert_eq!(artist.id, 12);
		assert_eq!(details, 12);
	}

	#[tokio::test]
	async fn artist_info_cancels_pending_details_before_resolving_an_alias() {
		let visibility = VisibilityPolicy::default();
		let request = resolve_artist(
			&visibility,
			21,
			async |id| {
				if id == 21 {
					tokio::task::yield_now().await;
					return Err(TidalError::ResourceNotFound(
						"artist".into(),
						id.to_string(),
					));
				}
				Ok(Arc::new(TidalArtist {
					id,
					..Default::default()
				}))
			},
			async { Ok(22) },
			async |id| {
				if id == 21 {
					std::future::pending::<()>().await;
				}
				id
			},
		);
		let (artist, details) = tokio::time::timeout(Duration::from_secs(1), request)
			.await
			.expect("pending lookup cancelled")
			.expect("artist");
		assert_eq!(artist.id, 22);
		assert_eq!(details, 22);
	}

	#[tokio::test]
	async fn artist_info_skips_blocked_details_and_never_retries_transient_errors_as_aliases() {
		let calls = std::cell::Cell::new(0);
		for id in [31, 32] {
			let result = resolve_artist(
				&VisibilityPolicy::new([31], [], []),
				id,
				async |id| {
					if id == 32 {
						return Err(TidalError::RateLimit);
					}
					Ok(Arc::new(TidalArtist {
						id,
						..Default::default()
					}))
				},
				async { panic!("unexpected alias") },
				async |id| {
					if id == 31 {
						calls.set(calls.get() + 1);
					}
				},
			)
			.await;
			assert!(result.is_none());
		}
		assert_eq!(calls.get(), 0);
	}

	#[test]
	fn test_get_artist_info_query_parsing_and_count_clamping() {
		let default_q: GetArtistInfoQuery = serde_qs::from_str("id=64518").unwrap();
		assert_eq!(default_q.id, "64518");
		assert_eq!(default_q.count, None);
		assert_eq!(resolve_artist_info_similar_limit(default_q.count), 20);

		let zero_q: GetArtistInfoQuery = serde_qs::from_str("id=64518&count=0").unwrap();
		assert_eq!(zero_q.count, Some(0));
		assert_eq!(resolve_artist_info_similar_limit(zero_q.count), 0);

		let negative_q: GetArtistInfoQuery = serde_qs::from_str("id=64518&count=-10").unwrap();
		assert_eq!(negative_q.count, Some(-10));
		assert_eq!(resolve_artist_info_similar_limit(negative_q.count), 0);

		let custom_q: GetArtistInfoQuery = serde_qs::from_str("id=64518&count=5").unwrap();
		assert_eq!(custom_q.count, Some(5));
		assert_eq!(resolve_artist_info_similar_limit(custom_q.count), 5);

		let huge_q: GetArtistInfoQuery = serde_qs::from_str("id=64518&count=999").unwrap();
		assert_eq!(huge_q.count, Some(999));
		assert_eq!(resolve_artist_info_similar_limit(huge_q.count), 500);
	}

	#[tokio::test]
	async fn unfiltered_album_page_fetches_only_the_requested_ids() {
		let calls = std::cell::Cell::new(0);
		let fetch = |id| {
			calls.set(calls.get() + 1);
			std::future::ready(Some(id))
		};
		let ids = || (1..=100).collect();
		let page = fetch_paginated_items_with(ids(), 80, 1, false, 25, fetch).await;
		assert_eq!(page, [81]);
		let page = fetch_paginated_items_with(ids(), 100, 10, false, 25, fetch).await;
		assert!(page.is_empty());
		assert_eq!(calls.get(), 1);
	}

	#[tokio::test]
	async fn filtered_album_pages_fetch_only_enough_ids_to_fill_the_page() {
		let calls = std::cell::Cell::new(0);
		let fetch = |id| {
			calls.set(calls.get() + 1);
			async move {
				if id == 1 {
					tokio::task::yield_now().await;
				}
				(id != 2).then_some(id)
			}
		};
		let ids = || (1..=100).collect();
		let page = fetch_paginated_items_with(ids(), 0, 1, true, 25, fetch).await;
		assert_eq!(page, [1]);
		assert_eq!(calls.replace(0), 1);
		let page = fetch_paginated_items_with(ids(), 0, 3, true, 25, fetch).await;
		assert_eq!(page, [1, 3, 4]);
		assert_eq!(calls.replace(0), 4);
		let page = fetch_paginated_items_with(ids(), 100, 1, true, 25, fetch).await;
		assert!(page.is_empty());
		assert_eq!(calls.get(), 0);
	}

	#[tokio::test]
	async fn test_fetch_paginated_items_stops_early_after_page_filled() {
		let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let calls_ref = calls.clone();
		let ids: Vec<i64> = (1..=100).collect();

		let page = fetch_paginated_items_with(ids, 2, 3, true, 4, move |id| {
			let calls = calls_ref.clone();
			async move {
				calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				(id % 2 == 1).then_some(id)
			}
		})
		.await;

		assert_eq!(page, vec![5, 7, 9]);
		assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 9);
	}

	#[test]
	fn test_artist_index_bucket_mapping_preserves_ascii_order() {
		let bucket_for = |name: &str| INDEX_LETTERS[artist_bucket(name)];
		assert_eq!(bucket_for("The Bees"), "B");
		assert_eq!(bucket_for("the  Animals"), "A");
		assert_eq!(bucket_for("An Artist"), "A");
		assert_eq!(bucket_for("A Flock of Seagulls"), "F");
		assert_eq!(bucket_for("Theodore"), "T");
		assert_eq!(bucket_for(""), "#");
		assert_eq!(bucket_for("123 Band"), "#");
		assert_eq!(bucket_for("Édith Piaf"), "#");
		assert_eq!(bucket_for("alpha"), "A");
		assert_eq!(bucket_for("Daft Punk"), "D");
		assert_eq!(bucket_for("zebra"), "Z");
		assert!(INDEX_LETTERS.windows(2).all(|w| w[0] < w[1]));
	}

	#[test]
	fn test_clean_artist_bio_html_tags_and_delimiters() {
		assert_eq!(clean_artist_bio(""), "");
		assert_eq!(clean_artist_bio("   \t\n  "), "");
		assert_eq!(clean_artist_bio("Plain artist bio."), "Plain artist bio.");
		assert_eq!(
			clean_artist_bio("  Plain artist bio with spaces.  "),
			"Plain artist bio with spaces."
		);
		assert_eq!(
			clean_artist_bio("<p>Hello <b>world</b>!</p>"),
			"Hello world!"
		);
		assert_eq!(
			clean_artist_bio("Empty <> brackets stay, <b>removed</b>."),
			"Empty <> brackets stay, removed."
		);
		assert_eq!(
			clean_artist_bio("Nested <<tag>> and <a<b>c> and <<<>"),
			"Nested > and c> and"
		);
		assert_eq!(
			clean_artist_bio("Unclosed <tag without end"),
			"Unclosed <tag without end"
		);
		assert_eq!(
			clean_artist_bio("Reversed > then < unclosed"),
			"Reversed > then < unclosed"
		);
		assert_eq!(
			clean_artist_bio("Multi-line <div\nclass=\"bio\">text</div>"),
			"Multi-line text"
		);
	}

	#[test]
	fn test_clean_artist_bio_wimp_links_and_edge_cases() {
		assert_eq!(
			clean_artist_bio("[wimpLink artistId=\"123\"]Daft Punk[/wimpLink]"),
			"Daft Punk"
		);
		assert_eq!(clean_artist_bio("[wimpLink]Bare[/wimpLink]"), "Bare");
		assert_eq!(
			clean_artist_bio("A [wimpLink id=1]One[/wimpLink] and [wimpLink id=2]Two[/wimpLink]!"),
			"A One and Two!"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink unclosed without bracket"),
			"[wimpLink unclosed without bracket"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink unclosed] without end tag"),
			"[wimpLink unclosed] without end tag"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink unclosed [wimpLink id=1]Alice[/wimpLink]"),
			"Alice"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink id=1]foo [wimpLink id=2]bar[/wimpLink]"),
			"foo [wimpLink id=2]bar"
		);
		assert_eq!(clean_artist_bio("[wimpLink a]b]c[/wimpLink]"), "b]c");
		assert_eq!(
			clean_artist_bio("[wimpLink foo [/wimpLink]"),
			"[wimpLink foo [/wimpLink]"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink foo [/wimpLink] bar [/wimpLink]"),
			"bar"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink a\nb]cross-line[/wimpLink]"),
			"[wimpLink a\nb]cross-line[/wimpLink]"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink a]cross\nline[/wimpLink]"),
			"[wimpLink a]cross\nline[/wimpLink]"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink a]bare\rcr[/wimpLink]"),
			"bare\rcr"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink a]crlf[/wimpLink]\r\nnext"),
			"crlf\r\nnext"
		);
		assert_eq!(
			clean_artist_bio("[wimp<br>Link id=1]split tag[/wimpLink]"),
			"split tag"
		);
		assert_eq!(
			clean_artist_bio("[wimpLink id=1]join<br\n/>lines[/wimpLink]"),
			"joinlines"
		);
	}

	#[test]
	fn test_clean_artist_bio_footer_multiline_and_unicode() {
		assert_eq!(clean_artist_bio("Bio text ~ AllMusic"), "Bio text");
		assert_eq!(clean_artist_bio("Bio ~ first ~ second"), "Bio");
		assert_eq!(
			clean_artist_bio("Line 1 ~ kept\nLine 2"),
			"Line 1 ~ kept\nLine 2"
		);
		assert_eq!(
			clean_artist_bio("Line 1 ~ kept\nLine 2 ~ removed"),
			"Line 1 ~ kept\nLine 2"
		);
		assert_eq!(
			clean_artist_bio("Trailing newline ~ kept\n"),
			"Trailing newline ~ kept"
		);
		assert_eq!(
			clean_artist_bio("Line 1\n~footer only on last line"),
			"Line 1"
		);
		assert_eq!(clean_artist_bio("~entire bio is footer"), "");
		assert_eq!(clean_artist_bio("Bio ~ <br\n/>joined footer"), "Bio");
		assert_eq!(
			clean_artist_bio("[wimpLink ~]no tilde left[/wimpLink]"),
			"no tilde left"
		);
		assert_eq!(clean_artist_bio("[wimpLink]has ~ inside[/wimpLink]"), "has");
		assert_eq!(
			clean_artist_bio(
				"  <b>Café</b> [wimpLink artistId=\"9\"]Björk 🎵[/wimpLink] — 日本語 ~ TiVo  "
			),
			"Café Björk 🎵 — 日本語"
		);
		assert_eq!(
			clean_artist_bio(
				"<日本語>Édith Piaf</日本語> [wimpLink label=\"★\"]★☆[/wimpLink]\nLine 2 ~ 🎶"
			),
			"Édith Piaf ★☆\nLine 2"
		);
		assert_eq!(
			clean_artist_bio("\u{00a0}Leading NBSP [wimpLink]ok[/wimpLink] trailing\u{3000}"),
			"Leading NBSP ok trailing"
		);
	}
}
