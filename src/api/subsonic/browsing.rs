use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::sync::Arc;

use crate::api::error::AppError;
use crate::api::listenbrainz::LISTENBRAINZ_CLIENT;
use crate::api::subsonic::models::{
	AlbumList, Artist, Child, Directory, Index, Indexes, InternetRadioStations, MusicFolder,
	MusicFolders, SimilarSongs, SubsonicResponseWrapper, TopSongs,
};
use crate::api::subsonic::response::{ApiResult, SubsonicResponder};
use crate::api::subsonic::{mapping, middleware::SubsonicContext};
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE};
use crate::tidal::manager::TidalClientManager;
use crate::tidal::models::entities::Album as TidalAlbum;
use crate::util::http_client::QsQuery;
use actix_web::{Responder, web};
use chrono::Datelike;
use futures_util::{StreamExt, stream};
use rand::seq::{IteratorRandom, SliceRandom};
use serde::Deserialize;

const ALBUM_TRACKS_PAGE_SIZE: u32 = 500;
const MAX_ALBUM_TRACK_PAGES: usize = 20;
const DEFAULT_RANDOM_GENRE: &str = "Pop";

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
			id: 1,
			name: Cow::Borrowed("Tidal"),
		}],
	});
	SubsonicResponder(resp)
}

pub async fn get_indexes(subsonic_ctx: actix_web::web::ReqData<SubsonicContext>) -> impl Responder {
	get_favorite_artists(subsonic_ctx, false).await
}

pub async fn get_artists(subsonic_ctx: actix_web::web::ReqData<SubsonicContext>) -> impl Responder {
	get_favorite_artists(subsonic_ctx, true).await
}

async fn get_favorite_artists(
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	as_artists_node: bool,
) -> impl Responder {
	let mut buckets: [Vec<Artist>; 27] = std::array::from_fn(|_| Vec::new());

	{
		let starred_lookup = subsonic_ctx.starred_lookup();
		let starred = starred_lookup.read();

		for (_, tidal_artist) in ARTIST_CACHE.iter() {
			if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
				continue;
			}
			let artist = mapping::map_tidal_artist_ref_with_starred(&tidal_artist, &starred);
			let bucket_idx = match artist.name.as_bytes().first() {
				Some(b @ b'A'..=b'Z') => (b - b'A' + 1) as usize,
				Some(b @ b'a'..=b'z') => (b - b'a' + 1) as usize,
				_ => 0,
			};
			buckets[bucket_idx].push(artist);
		}
	}

	let non_empty_count = buckets.iter().filter(|b| !b.is_empty()).count();
	let mut indexes = Vec::with_capacity(non_empty_count);
	for (i, mut artists) in buckets.into_iter().enumerate() {
		if artists.is_empty() {
			continue;
		}
		artists.sort_unstable_by(|a, b| a.name.cmp(&b.name));
		indexes.push(Index {
			name: Cow::Borrowed(INDEX_LETTERS[i]),
			artist: artists,
		});
	}

	let payload = Indexes {
		last_modified: chrono::Utc::now().timestamp_millis() as u64,
		ignored_articles: Some(Cow::Borrowed("")),
		index: indexes,
	};

	let mut resp = SubsonicResponseWrapper::ok();
	if as_artists_node {
		resp.response.artists = Some(payload);
	} else {
		resp.response.indexes = Some(payload);
	}

	SubsonicResponder(resp)
}

#[derive(Deserialize)]
pub struct TopSongsQuery {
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

	let count = query.count.unwrap_or(50).clamp(1, 500) as u32;
	let mut target_artist_id = None;

	if let Some(id_str) = &query.artist_id {
		if let Ok(id) = id_str.parse::<i64>() {
			target_artist_id = Some(id);
		}
	} else if let Some(artist_name) = &query.artist
		&& let Ok(search_res) = api.search_arc(artist_name, 1, 0).await
		&& let Some(artists) = search_res.artists.as_ref()
		&& let Some(first_artist) = artists.items.first()
	{
		target_artist_id = Some(first_artist.id);
	}

	let mut resp = SubsonicResponseWrapper::ok();
	if let Some(artist_id) = target_artist_id
		&& let Ok(top_tracks) = api.get_artist_top_tracks(artist_id, count, 0).await
	{
		let songs = mapping::map_tidal_tracks_batch(
			top_tracks
				.items
				.into_iter()
				.filter(|track| subsonic_ctx.visibility.allows_track(track))
				.take(count as usize),
			&subsonic_ctx,
			None,
			true,
		);
		resp.response.top_songs = Some(TopSongs { song: songs });
	}

	SubsonicResponder(resp)
}

pub async fn get_similar_songs(
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let limit = query.count.unwrap_or(50).clamp(1, 500) as u32;

	let Ok(track_id) = query.id.parse::<i64>() else {
		return SubsonicResponder(SubsonicResponseWrapper::error(70, "Invalid ID format"));
	};

	let Ok(recommendations) = api.get_track_recommendations(track_id, limit, 0).await else {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			70,
			"Song not found or recommendations not available",
		));
	};

	let songs = mapping::map_tidal_tracks_batch(
		recommendations
			.items
			.into_iter()
			.map(|rec| rec.track)
			.filter(|track| subsonic_ctx.visibility.allows_track(track)),
		&subsonic_ctx,
		None,
		true,
	);
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.similar_songs = Some(SimilarSongs { song: songs });
	SubsonicResponder(resp)
}

pub async fn get_album_info(
	req: actix_web::HttpRequest,
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let is_v2 = req.path().contains("getAlbumInfo2");
	let api = &subsonic_ctx.tidal_api;

	if let Ok(id) = query.id.parse::<i64>() {
		let album = if let Ok(album) = api.get_album_arc(id).await {
			Some(album)
		} else if let Ok(track) = api.get_track_arc(id).await {
			api.get_album_arc(track.album.id).await.ok()
		} else {
			None
		};

		if let Some(album) = album.filter(|album| subsonic_ctx.visibility.allows_album(album)) {
			let url_750 = album
				.cover
				.as_deref()
				.map(|c| mapping::build_tidal_image_url(c, "/750x750.jpg"));
			let large_image_url = album
				.cover
				.as_deref()
				.map(|c| mapping::build_tidal_image_url(c, "/1280x1280.jpg"));
			let info = crate::api::subsonic::models::AlbumInfo {
				notes: None,
				music_brainz_id: None,
				small_image_url: url_750.clone(),
				medium_image_url: url_750,
				large_image_url,
				last_fm_url: None,
			};

			let mut resp = SubsonicResponseWrapper::ok();
			if is_v2 {
				resp.response.album_info2 = Some(info);
			} else {
				resp.response.album_info = Some(info);
			}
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

	if let Ok(artist_id) = query.id.parse::<i64>()
		&& let Ok(artist) = api.get_artist_arc(artist_id).await
		&& subsonic_ctx.visibility.allows_artist(&artist)
	{
		let (bio_res, similars_res) = if similar_limit == 0 {
			(api.get_artist_bio_arc(artist_id).await, None)
		} else {
			let (bio_res, similars_res) = tokio::join!(
				api.get_artist_bio_arc(artist_id),
				api.get_similar_artists(artist_id, similar_limit, 0),
			);
			(bio_res, Some(similars_res))
		};

		let mut bio_str = None;
		if let Ok(bio) = bio_res {
			bio_str = Some(clean_artist_bio(&bio.text));
		}

		let similar_artists = if let Some(Ok(similars)) = similars_res {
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

		let picture = artist.picture.as_deref();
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
		return SubsonicResponder(resp);
	}

	SubsonicResponder(SubsonicResponseWrapper::error(70, "Artist not found"))
}

#[derive(Deserialize)]
pub struct RandomSongsQuery {
	pub size: Option<u32>,
	pub genre: Option<String>,
}

fn eq_case_insensitive(a: &str, b: &str) -> bool {
	if a.is_ascii() && b.is_ascii() {
		a.eq_ignore_ascii_case(b)
	} else {
		a.to_lowercase() == b.to_lowercase()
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

fn resolve_genre_path(
	genre: &str,
	categories: &[crate::tidal::models::entities::Category],
) -> String {
	let trimmed = genre.trim();
	if trimmed.is_empty() {
		return String::new();
	}

	let needle_non_ascii = (!trimmed.is_ascii()).then(|| trimmed.to_lowercase());
	categories
		.iter()
		.find(|cat| {
			let path = cat.path.trim();
			if path.is_empty() {
				return false;
			}
			let name = cat.name.trim();
			if let Some(needle) = &needle_non_ascii {
				name.to_lowercase() == *needle || path.to_lowercase() == *needle
			} else {
				eq_case_insensitive(name, trimmed) || eq_case_insensitive(path, trimmed)
			}
		})
		.map(|cat| cat.path.trim().to_string())
		.unwrap_or_else(|| trimmed.to_string())
}

fn pick_random_genre_path(
	categories: &[crate::tidal::models::entities::Category],
	rng: &mut impl rand::Rng,
) -> String {
	categories
		.iter()
		.map(|cat| cat.path.trim())
		.filter(|path| !path.is_empty())
		.choose(rng)
		.unwrap_or(DEFAULT_RANDOM_GENRE)
		.to_string()
}

async fn resolve_genre_for_api(api: &crate::tidal::api::TidalApi, genre: &str) -> String {
	let trimmed = genre.trim();
	if trimmed.is_empty() {
		return String::new();
	}

	match api.get_categories_arc().await {
		Ok(categories) => resolve_genre_path(trimmed, &categories),
		Err(error) => {
			tracing::warn!(
				genre = trimmed,
				%error,
				"Failed to load Tidal categories for genre resolution"
			);
			trimmed.to_string()
		}
	}
}

pub async fn get_random_songs(
	query: QsQuery<RandomSongsQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	let q = query.0;
	let size = q.size.unwrap_or(10).clamp(1, 500);
	let requested_genre = q.genre.as_deref().map(str::trim).filter(|g| !g.is_empty());

	let api = &subsonic_ctx.tidal_api;
	let genre_path = match requested_genre {
		Some(raw_genre) => resolve_genre_for_api(api, raw_genre).await,
		None => match api.get_categories_arc().await {
			Ok(categories) => {
				let mut rng = rand::rng();
				pick_random_genre_path(&categories, &mut rng)
			}
			Err(error) => {
				tracing::warn!(
					%error,
					"Failed to load Tidal categories for getRandomSongs, falling back to default genre"
				);
				DEFAULT_RANDOM_GENRE.to_string()
			}
		},
	};

	let mut random_songs: Vec<_> = match api
		.get_genre_tracks(&genre_path, std::cmp::max(size * 2, 50), 0)
		.await
	{
		Ok(tracks_result) => {
			let mut tracks = tracks_result.items;
			let mut rng = rand::rng();
			if subsonic_ctx.visibility.is_empty() {
				let take_n = (size as usize).min(tracks.len());
				let start = tracks.len() - take_n;
				let _ = tracks.partial_shuffle(&mut rng, take_n);
				mapping::map_tidal_tracks_batch(tracks.drain(start..), &subsonic_ctx, None, true)
			} else {
				tracks.shuffle(&mut rng);
				mapping::map_tidal_tracks_batch(
					tracks
						.into_iter()
						.filter(|track| subsonic_ctx.visibility.allows_track(track))
						.take(size as usize),
					&subsonic_ctx,
					None,
					true,
				)
			}
		}
		Err(error) => {
			tracing::warn!(
				genre = %genre_path,
				%error,
				"Failed to fetch Tidal genre tracks for getRandomSongs"
			);
			Vec::new()
		}
	};

	if requested_genre.is_none() && random_songs.is_empty() {
		let mut rng = rand::rng();
		let mut cached_tracks: Vec<_> = TRACK_CACHE
			.iter()
			.filter(|entry| subsonic_ctx.visibility.allows_track(&entry.1))
			.map(|(_, track)| track)
			.sample(&mut rng, size as usize);
		cached_tracks.shuffle(&mut rng);
		random_songs = mapping::map_tidal_tracks_ref_batch(cached_tracks, &subsonic_ctx, None);
	}

	let mut response = SubsonicResponseWrapper::ok();
	response.response.random_songs =
		Some(crate::api::subsonic::models::RandomSongs { song: random_songs });
	SubsonicResponder(response)
}

#[derive(Deserialize)]
pub struct SongsByGenreQuery {
	pub genre: Option<String>,
	pub count: Option<u32>,
	pub offset: Option<u32>,
}

pub async fn get_songs_by_genre(
	query: QsQuery<SongsByGenreQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	let Some(raw_genre) = query
		.genre
		.as_deref()
		.map(str::trim)
		.filter(|g| !g.is_empty())
	else {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Missing parameter 'genre'",
		));
	};
	let count = query.count.unwrap_or(20).clamp(1, 500);
	let offset = query.offset.unwrap_or(0);

	let api = &subsonic_ctx.tidal_api;
	let genre_path = resolve_genre_for_api(api, raw_genre).await;
	let genre_songs = match api.get_genre_tracks(&genre_path, count, offset).await {
		Ok(tracks_result) => mapping::map_tidal_tracks_batch(
			tracks_result
				.items
				.into_iter()
				.filter(|track| subsonic_ctx.visibility.allows_track(track)),
			&subsonic_ctx,
			None,
			true,
		),
		Err(error) => {
			tracing::warn!(
				genre = %genre_path,
				%error,
				"Failed to fetch Tidal genre tracks for getSongsByGenre"
			);
			Vec::new()
		}
	};

	let mut response = SubsonicResponseWrapper::ok();
	response.response.songs_by_genre =
		Some(crate::api::subsonic::models::SongsByGenre { song: genre_songs });
	SubsonicResponder(response)
}

pub async fn get_genres(subsonic_ctx: actix_web::web::ReqData<SubsonicContext>) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let genres_opt = if let Ok(categories) = api.get_categories_arc().await {
		let mut genres: Vec<_> = categories
			.iter()
			.map(|cat| crate::api::subsonic::models::Genre {
				value: cat.name.clone(),
				song_count: 1,
				album_count: 1,
			})
			.collect();

		genres.sort_unstable_by(|a, b| a.value.cmp(&b.value));
		Some(crate::api::subsonic::models::Genres {
			genre: Some(genres),
		})
	} else {
		None
	};

	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.genres = genres_opt;
	SubsonicResponder(resp)
}

#[derive(Deserialize)]
pub struct AlbumListQuery {
	pub r#type: String,
	pub size: Option<i32>,
	pub offset: Option<i32>,
	#[serde(rename = "fromYear")]
	pub from_year: Option<i32>,
	#[serde(rename = "toYear")]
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

fn dedupe_ordered_album_ids(album_ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
	let iter = album_ids.into_iter();
	let cap = iter.size_hint().0;
	let mut seen = HashSet::with_capacity(cap);
	let mut ordered = Vec::with_capacity(cap);
	for id in iter {
		if id > 0 && seen.insert(id) {
			ordered.push(id);
		}
	}
	ordered
}

fn fallback_cached_albums(
	subsonic_ctx: &SubsonicContext,
	offset: usize,
	size: usize,
) -> Vec<crate::api::subsonic::models::Album> {
	let selected = bounded_top_page(
		ALBUM_CACHE.iter().filter_map(|(id, album)| {
			subsonic_ctx
				.visibility
				.allows_album(&album)
				.then(|| ByIdAlbum { id: *id, album })
		}),
		offset,
		size,
	);

	mapping::map_tidal_albums_ref_batch(
		selected.into_iter().map(|entry| entry.album),
		subsonic_ctx,
		None,
	)
}

async fn fetch_paginated_items_with<T, R, F, Fut>(
	items: Vec<T>,
	offset: usize,
	size: usize,
	concurrency: usize,
	fetch: F,
) -> (Vec<R>, bool)
where
	F: Fn(T) -> Fut,
	Fut: std::future::Future<Output = Option<R>>,
{
	let target = offset.saturating_add(size);
	if target == 0 || items.is_empty() {
		return (Vec::new(), false);
	}

	let batch_size = concurrency.max(1);
	let mut collected = Vec::with_capacity(target.min(items.len()));
	let mut iter = items.into_iter();

	while collected.len() < target {
		let batch: Vec<T> = iter.by_ref().take(batch_size).collect();
		if batch.is_empty() {
			break;
		}
		let fetched = crate::util::fetch_concurrently(batch, batch_size, &fetch).await;
		collected.extend(fetched);
	}

	let had_any = !collected.is_empty();
	collected.truncate(target);
	if offset > 0 {
		let drop_count = offset.min(collected.len());
		collected.drain(..drop_count);
	}
	(collected, had_any)
}

async fn fetch_paginated_visible_albums(
	api: &crate::tidal::api::TidalApi,
	subsonic_ctx: &SubsonicContext,
	album_ids: Vec<i64>,
	offset: usize,
	size: usize,
) -> (Vec<crate::api::subsonic::models::Album>, bool) {
	let starred_lookup = subsonic_ctx.starred_lookup();
	let starred_ref = &starred_lookup;
	fetch_paginated_items_with(album_ids, offset, size, 25, |album_id| async move {
		let album = api.get_album_arc(album_id).await.ok()?;
		if !subsonic_ctx.visibility.allows_album(&album) {
			return None;
		}
		let starred = starred_ref.read();
		Some(mapping::map_tidal_album_ref_with_starred(
			&album, &starred, None,
		))
	})
	.await
}

pub async fn get_album_list(
	list_query: QsQuery<AlbumListQuery>,
	req: actix_web::HttpRequest,
	manager: web::Data<TidalClientManager>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let size = list_query.size.unwrap_or(10).clamp(1, 500) as usize;
	let offset = list_query.offset.unwrap_or(0).max(0) as u32;
	let current_year = chrono::Utc::now().year();
	let effective_type = if list_query.r#type == "byYear"
		&& by_year_routes_to_newest(list_query.from_year, list_query.to_year, current_year)
	{
		"newest"
	} else {
		list_query.r#type.as_str()
	};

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
	let mut fetched_via_external = false;

	if matches!(effective_type, "random" | "recent" | "frequent" | "newest")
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
		let lb_limit = (size + offset as usize).max(20) as u32;
		let lb_res = match effective_type {
			"random" => {
				LISTENBRAINZ_CLIENT
					.random_albums(&username, token.as_deref(), lb_limit)
					.await
			}
			"recent" => {
				LISTENBRAINZ_CLIENT
					.recent_tracks(&username, token.as_deref(), lb_limit)
					.await
			}
			"frequent" => {
				LISTENBRAINZ_CLIENT
					.top_albums(&username, token.as_deref(), lb_limit, None)
					.await
			}
			"newest" => {
				LISTENBRAINZ_CLIENT
					.fresh_releases(&username, token.as_deref(), lb_limit)
					.await
			}
			_ => unreachable!(),
		};

		match lb_res {
			Ok(lb_albums) if !lb_albums.is_empty() => {
				tracing::debug!(
					user = %subsonic_ctx.user,
					listenbrainz_user = %username,
					list_type = effective_type,
					fetched = lb_albums.len(),
					albums = ?lb_albums,
					"ListenBrainz returned albums for getAlbumList"
				);
				subsonic_albums.reserve(size);
				let starred_lookup = subsonic_ctx.starred_lookup();
				let mut search_stream = stream::iter(lb_albums)
					.map(|lb| {
						let mut query = String::with_capacity(lb.album.len() + 1 + lb.artist.len());
						query.push_str(&lb.album);
						query.push(' ');
						query.push_str(&lb.artist);
						async move { api.search_arc(&query, 1, 0).await.ok() }
					})
					.buffered(50);

				let mut skipped = 0;
				while let Some(Some(search_res)) = search_stream.next().await {
					if let Some(item) = search_res.albums.as_ref().and_then(|a| a.items.first()) {
						if !subsonic_ctx.visibility.allows_album(item) {
							continue;
						}
						if skipped < offset {
							skipped += 1;
							continue;
						}

						let starred = starred_lookup.read();
						subsonic_albums.push(mapping::map_tidal_album_ref_with_starred(
							item, &starred, None,
						));
					}
					if subsonic_albums.len() >= size {
						break;
					}
				}
				fetched_via_external = !subsonic_albums.is_empty() || offset > 0;
			}
			Ok(_) => {}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					list_type = effective_type,
					error = %error,
					error_debug = ?error,
					"ListenBrainz album list request failed, falling back to cache"
				);
			}
		}
	}

	if !fetched_via_external {
		if effective_type == "random" {
			let mut rng = rand::rng();
			let sampled: Vec<_> = ALBUM_CACHE
				.iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(&album.1))
				.map(|(_, album)| album)
				.sample(&mut rng, size);
			subsonic_albums = mapping::map_tidal_albums_ref_batch(sampled, &subsonic_ctx, None);
		} else if effective_type == "byYear" {
			let descending = matches!(
				(list_query.from_year, list_query.to_year),
				(Some(from), Some(to)) if from > to
			);
			let selected = bounded_top_page(
				ALBUM_CACHE.iter().filter_map(|(id, album)| {
					if !subsonic_ctx.visibility.allows_album(&album) {
						return None;
					}
					let year = mapping::extract_year(album.release_date.as_deref());
					if album_matches_year_filter(year, list_query.from_year, list_query.to_year) {
						Some(ByYearAlbum {
							year: year.unwrap_or_default(),
							descending,
							id: *id,
							album,
						})
					} else {
						None
					}
				}),
				offset as usize,
				size,
			);
			subsonic_albums = mapping::map_tidal_albums_ref_batch(
				selected.into_iter().map(|entry| entry.album),
				&subsonic_ctx,
				None,
			);
		} else if effective_type == "newest" {
			let selected = bounded_top_page(
				ALBUM_CACHE.iter().filter_map(|(id, album)| {
					subsonic_ctx
						.visibility
						.allows_album(&album)
						.then(|| NewestAlbum { id: *id, album })
				}),
				offset as usize,
				size,
			);
			subsonic_albums = mapping::map_tidal_albums_ref_batch(
				selected.into_iter().map(|entry| entry.album),
				&subsonic_ctx,
				None,
			);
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
				let (visible_albums, _) = fetch_paginated_visible_albums(
					api,
					ctx_ref,
					parsed_album_ids,
					offset as usize,
					size,
				)
				.await;
				subsonic_albums = visible_albums;
			} else if let Some(user_id) = api.user_id() {
				match api.get_favorite_albums(user_id, 500, 0).await {
					Ok(fav_albums) => {
						subsonic_albums = mapping::map_tidal_albums_batch(
							fav_albums
								.items
								.into_iter()
								.map(|fav| fav.item)
								.filter(|album| ctx_ref.visibility.allows_album(album))
								.skip(offset as usize)
								.take(size),
							ctx_ref,
							None,
							true,
						);
					}
					Err(error) => {
						tracing::warn!(
							user = %subsonic_ctx.user,
							error = %error,
							"Failed to load Tidal favorite albums for getAlbumList"
						);
					}
				}
			}
		} else if effective_type == "alphabeticalByName" {
			let selected = bounded_top_page(
				ALBUM_CACHE.iter().filter_map(|(_, album)| {
					subsonic_ctx
						.visibility
						.allows_album(&album)
						.then_some(AlphaByNameAlbum(album))
				}),
				offset as usize,
				size,
			);
			subsonic_albums = mapping::map_tidal_albums_ref_batch(
				selected.into_iter().map(|entry| entry.0),
				&subsonic_ctx,
				None,
			);
		} else if effective_type == "alphabeticalByArtist" {
			let selected = bounded_top_page(
				ALBUM_CACHE.iter().filter_map(|(_, album)| {
					subsonic_ctx
						.visibility
						.allows_album(&album)
						.then_some(AlphaByArtistAlbum(album))
				}),
				offset as usize,
				size,
			);
			subsonic_albums = mapping::map_tidal_albums_ref_batch(
				selected.into_iter().map(|entry| entry.0),
				&subsonic_ctx,
				None,
			);
		} else if matches!(effective_type, "recent" | "frequent") {
			let scrobble_limit = size
				.saturating_add(offset as usize)
				.saturating_mul(10)
				.clamp(100, 1000) as i64;
			let scrobbles_res = if effective_type == "frequent" {
				manager
					.db
					.list_frequent_scrobbles(&subsonic_ctx.user, scrobble_limit)
					.await
			} else {
				manager
					.db
					.list_recent_scrobbles(&subsonic_ctx.user, scrobble_limit)
					.await
			};
			let scrobbles = match scrobbles_res {
				Ok(scrobbles) => scrobbles,
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						list_type = effective_type,
						error = %error,
						"Failed to load scrobbles for getAlbumList, falling back to cache"
					);
					Vec::new()
				}
			};

			let ctx_ref = &*subsonic_ctx;
			let scrobble_album_ids = if !scrobbles.is_empty() {
				let unique_track_ids = dedupe_ordered_album_ids(
					scrobbles
						.into_iter()
						.filter_map(|s| s.track_id.parse::<i64>().ok()),
				);
				let track_album_ids =
					crate::util::fetch_concurrently(unique_track_ids, 25, |track_id| async move {
						let track = api.get_track_arc(track_id).await.ok()?;
						if !ctx_ref.visibility.allows_track(&track) {
							return None;
						}
						Some(track.album.id)
					})
					.await;
				dedupe_ordered_album_ids(track_album_ids)
			} else {
				Vec::new()
			};

			if !scrobble_album_ids.is_empty() {
				let (visible_albums, had_any_visible) = fetch_paginated_visible_albums(
					api,
					ctx_ref,
					scrobble_album_ids,
					offset as usize,
					size,
				)
				.await;
				if had_any_visible {
					subsonic_albums = visible_albums;
				} else {
					subsonic_albums = fallback_cached_albums(&subsonic_ctx, offset as usize, size);
				}
			} else {
				subsonic_albums = fallback_cached_albums(&subsonic_ctx, offset as usize, size);
			}
		} else {
			subsonic_albums = fallback_cached_albums(&subsonic_ctx, offset as usize, size);
		}
	}

	let mut resp = SubsonicResponseWrapper::ok();
	let album_list = Some(AlbumList {
		album: subsonic_albums,
	});

	if req.path().contains("getAlbumList2") {
		resp.response.album_list2 = album_list;
	} else {
		resp.response.album_list = album_list;
	}

	SubsonicResponder(resp)
}

pub(crate) async fn fetch_all_album_tracks(
	api: &crate::tidal::api::TidalApi,
	album_id: i64,
) -> Vec<crate::tidal::models::entities::Track> {
	fetch_all_album_tracks_with(
		ALBUM_TRACKS_PAGE_SIZE,
		MAX_ALBUM_TRACK_PAGES,
		|limit, offset| async move { api.get_album_tracks(album_id, limit, offset).await },
	)
	.await
}

async fn fetch_all_album_tracks_with<F, Fut>(
	page_size: u32,
	max_pages: usize,
	mut fetch_page: F,
) -> Vec<crate::tidal::models::entities::Track>
where
	F: FnMut(u32, u32) -> Fut,
	Fut: std::future::Future<
			Output = Result<
				crate::tidal::models::SearchResultItems<crate::tidal::models::entities::Track>,
				crate::tidal::error::TidalError,
			>,
		>,
{
	let mut all_tracks = Vec::new();
	let mut offset = 0u32;

	for _ in 0..max_pages {
		let Ok(page) = fetch_page(page_size, offset).await else {
			break;
		};
		let received = page.items.len();
		let total = page
			.total_number_of_items
			.and_then(|n| usize::try_from(n).ok());

		if all_tracks.is_empty() {
			all_tracks = page.items;
		} else {
			all_tracks.extend(page.items);
		}

		if received == 0 {
			break;
		}
		if let Some(total) = total {
			if all_tracks.len() >= total {
				break;
			}
			let max_expected = total.min((page_size as usize).saturating_mul(max_pages));
			if max_expected > all_tracks.capacity() {
				all_tracks.reserve(max_expected - all_tracks.len());
			}
		} else if received < page_size as usize {
			break;
		}

		let Some(next_offset) = offset.checked_add(received as u32) else {
			break;
		};
		offset = next_offset;
	}

	all_tracks
}

fn merge_artist_discography(
	artist_id: i64,
	albums_res: Result<
		crate::tidal::models::SearchResultItems<TidalAlbum>,
		crate::tidal::error::TidalError,
	>,
	singles_res: Result<
		crate::tidal::models::SearchResultItems<TidalAlbum>,
		crate::tidal::error::TidalError,
	>,
) -> Vec<TidalAlbum> {
	let albums_items = match albums_res {
		Ok(res) => res.items,
		Err(error) => {
			tracing::warn!(artist_id, %error, "Failed to fetch artist albums");
			Vec::new()
		}
	};
	let singles_items = match singles_res {
		Ok(res) => res.items,
		Err(error) => {
			tracing::warn!(artist_id, %error, "Failed to fetch artist singles");
			Vec::new()
		}
	};
	mapping::dedupe_albums(albums_items.into_iter().chain(singles_items))
}

async fn fetch_artist_discography(
	api: &crate::tidal::api::TidalApi,
	artist_id: i64,
) -> Vec<TidalAlbum> {
	let (albums_res, singles_res) = tokio::join!(
		api.get_artist_albums(artist_id, 500, 0),
		api.get_artist_singles(artist_id, 500, 0),
	);
	merge_artist_discography(artist_id, albums_res, singles_res)
}

pub async fn get_album(
	query: QsQuery<IdQuery>,
	_manager: web::Data<TidalClientManager>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> ApiResult {
	ApiResult::from_result(
		async move {
			let api = &subsonic_ctx.tidal_api;

			let album_id = query
				.id
				.parse::<i64>()
				.map_err(|_| AppError::BadRequest("Invalid album ID".into()))?;

			let tidal_album = api.get_album_arc(album_id).await?;
			if !subsonic_ctx.visibility.allows_album(&tidal_album) {
				return Err(AppError::NotFound("Album not found".into()));
			}
			let tracks = fetch_all_album_tracks(api, album_id).await;
			let songs = mapping::map_tidal_tracks_batch(
				tracks
					.into_iter()
					.filter(|track| subsonic_ctx.visibility.allows_track(track)),
				&subsonic_ctx,
				Some(&tidal_album),
				true,
			);

			let starred_lookup = subsonic_ctx.starred_lookup();
			let starred = starred_lookup.read();
			let mut subsonic_album =
				mapping::map_tidal_album_ref_with_starred(&tidal_album, &starred, None);
			drop(starred);

			subsonic_album.song_count = songs.len() as i32;
			subsonic_album.duration = songs.iter().map(|song| song.duration).sum();
			subsonic_album.song = Some(songs);

			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.album = Some(subsonic_album);
			Ok::<_, AppError>(resp)
		}
		.await,
	)
}

pub async fn get_artist(
	query: QsQuery<IdQuery>,
	_manager: web::Data<TidalClientManager>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> ApiResult {
	ApiResult::from_result(
		async move {
			let api = &subsonic_ctx.tidal_api;

			let artist_id = query
				.id
				.parse::<i64>()
				.map_err(|_| AppError::BadRequest("Invalid artist ID".into()))?;

			let tidal_artist = api.get_artist_arc(artist_id).await?;
			if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
				return Err(AppError::NotFound("Artist not found".into()));
			}
			let discography = fetch_artist_discography(api, artist_id).await;
			let albums = mapping::map_tidal_albums_batch(
				discography
					.into_iter()
					.filter(|album| subsonic_ctx.visibility.allows_album(album)),
				&subsonic_ctx,
				Some(std::slice::from_ref(&*tidal_artist)),
				true,
			);

			let starred_lookup = subsonic_ctx.starred_lookup();
			let starred = starred_lookup.read();
			let mut subsonic_artist =
				mapping::map_tidal_artist_ref_with_starred(&tidal_artist, &starred);
			drop(starred);

			subsonic_artist.album_count = albums.len() as i32;
			subsonic_artist.album = Some(albums);

			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.artist = Some(subsonic_artist);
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

			let starred_lookup = subsonic_ctx.starred_lookup();
			let starred = starred_lookup.read();
			let mut song = mapping::map_tidal_track_ref_with_starred(&track, &starred, None, None);
			drop(starred);
			mapping::apply_cached_playback(&mut song, api, track_id);

			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.song = Some(song);
			Ok::<_, AppError>(resp)
		}
		.await,
	)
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
		});
		return SubsonicResponder(resp);
	}

	if let Ok(num_id) = query.id.parse::<i64>() {
		let folder_id = query.0.id;
		if let Ok(tidal_album) = api.get_album_arc(num_id).await {
			if !subsonic_ctx.visibility.allows_album(&tidal_album) {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					70,
					"Directory not found",
				));
			}
			let tracks = fetch_all_album_tracks(api, num_id).await;
			let songs = mapping::map_tidal_tracks_batch(
				tracks
					.into_iter()
					.filter(|track| subsonic_ctx.visibility.allows_track(track)),
				&subsonic_ctx,
				Some(&tidal_album),
				true,
			);
			let children: Vec<_> = songs
				.into_iter()
				.map(|song| Child::from_song(song, &folder_id))
				.collect();
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.directory = Some(Directory {
				id: Cow::Owned(folder_id),
				parent: None,
				name: Cow::Owned(tidal_album.title.clone()),
				child: Some(children),
			});
			return SubsonicResponder(resp);
		}

		if let Ok(tidal_artist) = api.get_artist_arc(num_id).await {
			if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					70,
					"Directory not found",
				));
			}
			let discography = fetch_artist_discography(api, num_id).await;
			let albums = mapping::map_tidal_albums_batch(
				discography
					.into_iter()
					.filter(|album| subsonic_ctx.visibility.allows_album(album)),
				&subsonic_ctx,
				Some(std::slice::from_ref(&*tidal_artist)),
				true,
			);
			let children: Vec<_> = albums
				.into_iter()
				.map(|album| Child::from_album(album, &folder_id))
				.collect();
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.directory = Some(Directory {
				id: Cow::Owned(folder_id),
				parent: Some(Cow::Borrowed("1")),
				name: Cow::Owned(tidal_artist.name.clone()),
				child: Some(children),
			});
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
	use actix_web::body::to_bytes;
	use actix_web::test::TestRequest;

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

		// Verify bounded_top_page matches full alphabetical ordering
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

	#[test]
	fn test_dedupe_ordered_album_ids_preserves_recency() {
		assert_eq!(
			dedupe_ordered_album_ids([0, -5, 42, 17, 42, 99, 17, 8]),
			vec![42, 17, 99, 8]
		);
	}

	#[tokio::test]
	async fn test_fetch_all_album_tracks_paginates_until_total() {
		use crate::tidal::models::SearchResultItems;
		use crate::tidal::models::entities::Track;

		let offsets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let offsets_clone = offsets.clone();

		let tracks = fetch_all_album_tracks_with(500, 10, move |_limit, offset| {
			let offsets = offsets_clone.clone();
			async move {
				offsets.lock().unwrap().push(offset);
				let total = 230usize;
				let start = offset as usize;
				let end = (start + 100).min(total);
				let items = (start..end)
					.map(|i| Track {
						id: i as i64 + 1,
						track_number: i as i32 + 1,
						..Default::default()
					})
					.collect();
				Ok(SearchResultItems {
					items,
					limit: Some(100),
					offset: Some(offset as i32),
					total_number_of_items: Some(total as i32),
				})
			}
		})
		.await;

		assert_eq!(tracks.len(), 230);
		assert_eq!(*offsets.lock().unwrap(), vec![0, 100, 200]);
	}

	#[test]
	fn test_merge_artist_discography_keeps_successful_side() {
		use crate::tidal::error::TidalError;
		use crate::tidal::models::SearchResultItems;
		use crate::tidal::models::entities::Album as TidalAlbum;

		let album = TidalAlbum {
			id: 10,
			title: "LP".to_string(),
			..Default::default()
		};
		let single = TidalAlbum {
			id: 20,
			title: "Single".to_string(),
			..Default::default()
		};

		let only_albums = merge_artist_discography(
			1,
			Ok(SearchResultItems {
				items: vec![album.clone()],
				..Default::default()
			}),
			Err(TidalError::Unexpected("singles unavailable".to_string())),
		);
		assert_eq!(only_albums.len(), 1);
		assert_eq!(only_albums[0].id, 10);

		let only_singles = merge_artist_discography(
			1,
			Err(TidalError::Unexpected("albums unavailable".to_string())),
			Ok(SearchResultItems {
				items: vec![single],
				..Default::default()
			}),
		);
		assert_eq!(only_singles.len(), 1);
		assert_eq!(only_singles[0].id, 20);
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
			},
			Category {
				id: "2".to_string(),
				name: "Hip Hop / Rap".to_string(),
				path: "hip-hop-rap".to_string(),
				image: None,
			},
			Category {
				id: "3".to_string(),
				name: "Empty Path".to_string(),
				path: "   ".to_string(),
				image: None,
			},
		];

		// Exact display name match
		assert_eq!(
			resolve_genre_path("Indie / Rock", &categories),
			"indie-rock"
		);
		assert_eq!(
			resolve_genre_path("Hip Hop / Rap", &categories),
			"hip-hop-rap"
		);

		// Case-insensitive and whitespace-trimmed name match
		assert_eq!(
			resolve_genre_path("  indie / rock  ", &categories),
			"indie-rock"
		);
		assert_eq!(
			resolve_genre_path("HIP HOP / RAP", &categories),
			"hip-hop-rap"
		);

		// Path passthrough (exact and case-insensitive)
		assert_eq!(resolve_genre_path("indie-rock", &categories), "indie-rock");
		assert_eq!(
			resolve_genre_path("HIP-HOP-RAP", &categories),
			"hip-hop-rap"
		);

		// Category with blank path is ignored; falls back to raw trimmed input
		assert_eq!(resolve_genre_path("Empty Path", &categories), "Empty Path");

		// Unknown genre falls back to raw trimmed input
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
		}];
		assert_eq!(pick_random_genre_path(&blank_only, &mut rng), "Pop");

		let mixed = vec![
			Category {
				id: "1".to_string(),
				name: "Blank".to_string(),
				path: "".to_string(),
				image: None,
			},
			Category {
				id: "2".to_string(),
				name: "Indie / Rock".to_string(),
				path: "indie-rock".to_string(),
				image: None,
			},
			Category {
				id: "3".to_string(),
				name: "Jazz".to_string(),
				path: "jazz".to_string(),
				image: None,
			},
		];
		for _ in 0..20 {
			let picked = pick_random_genre_path(&mixed, &mut rng);
			assert!(picked == "indie-rock" || picked == "jazz");
		}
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
	async fn test_fetch_paginated_items_stops_early_after_page_filled() {
		let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let calls_ref = calls.clone();
		let ids: Vec<i64> = (1..=100).collect();

		let (page, had_any) = fetch_paginated_items_with(ids, 2, 3, 4, move |id| {
			let calls = calls_ref.clone();
			async move {
				calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				(id % 2 == 1).then_some(id)
			}
		})
		.await;

		assert!(had_any);
		assert_eq!(page, vec![5, 7, 9]);
		// Needed 5 odd items (1,3,5,7,9) -> 3 batches of 4 = 12 fetches instead of all 100.
		assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 12);
	}

	#[test]
	fn test_artist_index_bucket_mapping_preserves_ascii_order() {
		let bucket_for = |name: &str| {
			let idx = match name.as_bytes().first() {
				Some(b @ b'A'..=b'Z') => (b - b'A' + 1) as usize,
				Some(b @ b'a'..=b'z') => (b - b'a' + 1) as usize,
				_ => 0,
			};
			INDEX_LETTERS[idx]
		};
		assert_eq!(bucket_for(""), "#");
		assert_eq!(bucket_for("123 Band"), "#");
		assert_eq!(bucket_for("Édith Piaf"), "#");
		assert_eq!(bucket_for("alpha"), "A");
		assert_eq!(bucket_for("Daft Punk"), "D");
		assert_eq!(bucket_for("zebra"), "Z");
		// Verify INDEX_LETTERS matches BTreeMap<String, _> lexicographical order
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
