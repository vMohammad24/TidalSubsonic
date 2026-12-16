use crate::api::listenbrainz::LISTENBRAINZ_CLIENT;
use crate::api::subsonic::models::{
	AlbumList, Artist, Child, Directory, Index, Indexes, InternetRadioStations, MusicFolder,
	MusicFolders, SimilarSongs, SubsonicResponseWrapper, TopSongs,
};
use crate::api::subsonic::response::SubsonicResponder;
use crate::api::subsonic::{mapping, middleware::SubsonicContext};
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE};
use crate::tidal::manager::TidalClientManager;
use crate::util::http_client::QsQuery;
use actix_web::{Responder, web};
use chrono::Datelike;
use futures_util::{StreamExt, stream};
use rand::seq::{IteratorRandom, SliceRandom};
use regex::Regex;
use serde::Deserialize;
use std::collections::HashSet;

const ALBUM_TRACKS_PAGE_SIZE: u32 = 500;
const MAX_ALBUM_TRACK_PAGES: usize = 20;
const DEFAULT_RANDOM_GENRE: &str = "Pop";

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
			name: "Tidal".to_string(),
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
	let mut resp = SubsonicResponseWrapper::ok();
	let mut index_map: std::collections::BTreeMap<String, Vec<Artist>> =
		std::collections::BTreeMap::new();

	for artist_entry in ARTIST_CACHE.iter() {
		if !subsonic_ctx.visibility.allows_artist(&artist_entry.1) {
			continue;
		}
		let artist = crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
			&artist_entry.1,
			Some(&subsonic_ctx),
		);
		let first_char = artist.name.chars().next().unwrap_or('#');
		let initial = if first_char.is_ascii_alphabetic() {
			first_char.to_ascii_uppercase().to_string()
		} else {
			"#".to_string()
		};
		index_map.entry(initial).or_default().push(artist);
	}

	let mut indexes = Vec::new();
	for (name, mut artists) in index_map {
		artists.sort_unstable_by(|a, b| a.name.cmp(&b.name));
		indexes.push(Index {
			name,
			artist: artists,
		});
	}

	let payload = Indexes {
		last_modified: chrono::Utc::now().timestamp_millis() as u64,
		ignored_articles: Some("".to_string()),
		index: indexes,
	};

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
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let mut resp = SubsonicResponseWrapper::ok();

	let count = query.count.unwrap_or(50).clamp(1, 500) as u32;
	let mut target_artist_id = None;

	if let Some(id_str) = &query.artist_id {
		if let Ok(id) = id_str.parse::<i64>() {
			target_artist_id = Some(id);
		}
	} else if let Some(artist_name) = &query.artist
		&& let Ok(search_res) = api.search(artist_name, 1, 0).await
		&& let Some(artists) = search_res.artists
		&& let Some(first_artist) = artists.items.first()
	{
		target_artist_id = Some(first_artist.id);
	}

	if let Some(artist_id) = target_artist_id
		&& let Ok(top_tracks) = api.get_artist_top_tracks(artist_id, count, 0).await
	{
		let songs: Vec<_> = top_tracks
			.items
			.into_iter()
			.filter(|track| subsonic_ctx.visibility.allows_track(track))
			.take(count as usize)
			.map(|track| {
				crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
					&track,
					Some(&subsonic_ctx),
					None,
					None,
				)
			})
			.collect();
		resp.response.top_songs = Some(TopSongs { song: songs });
	}

	SubsonicResponder(resp)
}

pub async fn get_similar_songs(
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let mut resp = SubsonicResponseWrapper::ok();
	let limit = query.count.unwrap_or(50).clamp(1, 500) as u32;

	if let Ok(track_id) = query.id.parse::<i64>() {
		if let Ok(recommendations) = api.get_track_recommendations(track_id, limit, 0).await {
			let songs: Vec<_> = recommendations
				.items
				.into_iter()
				.filter(|item| subsonic_ctx.visibility.allows_track(&item.track))
				.map(|rec_item| {
					crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
						&rec_item.track,
						Some(&subsonic_ctx),
						None,
						None,
					)
				})
				.collect();
			resp.response.similar_songs = Some(SimilarSongs { song: songs });
		} else {
			return SubsonicResponder(SubsonicResponseWrapper::error(
				70,
				"Song not found or recommendations not available",
			));
		}
	} else {
		return SubsonicResponder(SubsonicResponseWrapper::error(70, "Invalid ID format"));
	}

	SubsonicResponder(resp)
}

pub async fn get_album_info(
	req: actix_web::HttpRequest,
	query: QsQuery<IdQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let is_v2 = req.path().contains("getAlbumInfo2");
	let mut resp = SubsonicResponseWrapper::ok();
	let api = &subsonic_ctx.tidal_api;

	if let Ok(id) = query.id.parse::<i64>() {
		let album = if let Ok(album) = api.get_album(id).await {
			Some(album)
		} else if let Ok(track) = api.get_track(id).await {
			api.get_album(track.album.id).await.ok()
		} else {
			None
		};

		if let Some(album) = album.filter(|album| subsonic_ctx.visibility.allows_album(album)) {
			let info = crate::api::subsonic::models::AlbumInfo {
				notes: None,
				music_brainz_id: None,
				small_image_url: album.cover.as_ref().map(|c| api.get_image_url(c, 750, 750)),
				medium_image_url: album.cover.as_ref().map(|c| api.get_image_url(c, 750, 750)),
				large_image_url: album
					.cover
					.as_ref()
					.map(|c| api.get_image_url(c, 1280, 1280)),
				last_fm_url: None,
			};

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
	let mut resp = SubsonicResponseWrapper::ok();
	let api = &subsonic_ctx.tidal_api;
	let similar_limit = resolve_artist_info_similar_limit(query.count);

	if let Ok(artist_id) = query.id.parse::<i64>()
		&& let Ok(artist) = api.get_artist(artist_id).await
		&& subsonic_ctx.visibility.allows_artist(&artist)
	{
		let (bio_res, similars_res) = if similar_limit == 0 {
			(api.get_artist_bio(artist_id).await, None)
		} else {
			let (bio_res, similars_res) = tokio::join!(
				api.get_artist_bio(artist_id),
				api.get_similar_artists(artist_id, similar_limit, 0),
			);
			(bio_res, Some(similars_res))
		};

		let mut bio_str = None;
		if let Ok(bio) = bio_res {
			static RE_TAGS: std::sync::LazyLock<Regex> =
				std::sync::LazyLock::new(|| Regex::new(r"<[^>]+>").expect("valid static regex"));
			static RE_WIMP: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
				Regex::new(r"\[wimpLink.*?\](.*?)\[/wimpLink\]").expect("valid static regex")
			});
			static RE_FOOTER: std::sync::LazyLock<Regex> =
				std::sync::LazyLock::new(|| Regex::new(r"~.*$").expect("valid static regex"));

			let cleaned = RE_TAGS.replace_all(&bio.text, "");
			let cleaned = RE_WIMP.replace_all(&cleaned, "$1");
			let cleaned = RE_FOOTER.replace_all(&cleaned, "");

			bio_str = Some(cleaned.trim().to_string());
		}

		let mut similar_artists = Vec::new();
		if let Some(Ok(similars)) = similars_res {
			for a in similars
				.items
				.into_iter()
				.filter(|artist| subsonic_ctx.visibility.allows_artist(artist))
				.take(similar_limit as usize)
			{
				similar_artists.push(crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
					&a,
					Some(&subsonic_ctx),
				));
			}
		}

		let info = crate::api::subsonic::models::ArtistInfoBase {
			biography: bio_str,
			similar_artist: if similar_artists.is_empty() {
				None
			} else {
				Some(similar_artists)
			},
			small_image_url: artist
				.picture
				.as_ref()
				.map(|p| api.get_image_url(p, 750, 750)),
			medium_image_url: artist
				.picture
				.as_ref()
				.map(|p| api.get_image_url(p, 1000, 1000)),
			large_image_url: artist
				.picture
				.as_ref()
				.map(|p| api.get_image_url(p, 1500, 1500)),
			last_fm_url: None,
		};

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

fn resolve_genre_path(
	genre: &str,
	categories: &[crate::tidal::models::entities::Category],
) -> String {
	let trimmed = genre.trim();
	if trimmed.is_empty() {
		return String::new();
	}

	let needle = trimmed.to_lowercase();
	categories
		.iter()
		.find(|cat| {
			let path = cat.path.trim();
			!path.is_empty()
				&& (cat.name.trim().to_lowercase() == needle || path.to_lowercase() == needle)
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

	match api.get_categories().await {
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

	let mut response = SubsonicResponseWrapper::ok();

	let api = &subsonic_ctx.tidal_api;
	let genre_path = match requested_genre {
		Some(raw_genre) => resolve_genre_for_api(api, raw_genre).await,
		None => match api.get_categories().await {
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
			tracks.shuffle(&mut rand::rng());

			tracks
				.into_iter()
				.filter(|track| subsonic_ctx.visibility.allows_track(track))
				.take(size as usize)
				.map(|track| {
					crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
						&track,
						Some(&subsonic_ctx),
						None,
						None,
					)
				})
				.collect()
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
			.sample(&mut rng, size as usize);
		cached_tracks.shuffle(&mut rng);
		random_songs = cached_tracks
			.into_iter()
			.map(|entry| {
				crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
					&entry.1,
					Some(&subsonic_ctx),
					None,
					None,
				)
			})
			.collect();
	}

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

	let mut response = SubsonicResponseWrapper::ok();

	let api = &subsonic_ctx.tidal_api;
	let genre_path = resolve_genre_for_api(api, raw_genre).await;
	let genre_songs = match api.get_genre_tracks(&genre_path, count, offset).await {
		Ok(tracks_result) => tracks_result
			.items
			.into_iter()
			.filter(|track| subsonic_ctx.visibility.allows_track(track))
			.map(|track| {
				crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
					&track,
					Some(&subsonic_ctx),
					None,
					None,
				)
			})
			.collect(),
		Err(error) => {
			tracing::warn!(
				genre = %genre_path,
				%error,
				"Failed to fetch Tidal genre tracks for getSongsByGenre"
			);
			Vec::new()
		}
	};

	response.response.songs_by_genre =
		Some(crate::api::subsonic::models::SongsByGenre { song: genre_songs });
	SubsonicResponder(response)
}

pub async fn get_genres(subsonic_ctx: actix_web::web::ReqData<SubsonicContext>) -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();

	let api = &subsonic_ctx.tidal_api;

	if let Ok(categories) = api.get_categories().await {
		let mut genres: Vec<_> = categories
			.into_iter()
			.map(|cat| crate::api::subsonic::models::Genre {
				value: cat.name,
				song_count: 1,
				album_count: 1,
			})
			.collect();

		genres.sort_unstable_by(|a, b| a.value.cmp(&b.value));
		resp.response.genres = Some(crate::api::subsonic::models::Genres {
			genre: Some(genres),
		});
	}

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

fn album_primary_artist_name(album: &crate::tidal::models::entities::Album) -> &str {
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

fn sort_albums_alphabetical_by_name(albums: &mut [crate::tidal::models::entities::Album]) {
	albums.sort_by_cached_key(|album| (album.title.to_lowercase(), album.id));
}

fn sort_albums_alphabetical_by_artist(albums: &mut [crate::tidal::models::entities::Album]) {
	albums.sort_by_cached_key(|album| {
		(
			album_primary_artist_name(album).to_lowercase(),
			album.title.to_lowercase(),
			album.id,
		)
	});
}

fn dedupe_ordered_album_ids(album_ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
	let mut seen = HashSet::new();
	let mut ordered = Vec::new();
	for id in album_ids {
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
	let mut albums: Vec<_> = ALBUM_CACHE
		.iter()
		.filter(|album| subsonic_ctx.visibility.allows_album(&album.1))
		.collect();
	albums.sort_unstable_by(|a, b| a.0.cmp(&b.0));

	albums
		.into_iter()
		.skip(offset)
		.take(size)
		.map(|album| mapping::map_tidal_album_to_subsonic(&album.1, Some(subsonic_ctx), None))
		.collect()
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
	let page = collected.into_iter().skip(offset).take(size).collect();
	(page, had_any)
}

async fn fetch_paginated_visible_albums(
	api: &crate::tidal::api::TidalApi,
	subsonic_ctx: &SubsonicContext,
	album_ids: Vec<i64>,
	offset: usize,
	size: usize,
) -> (Vec<crate::api::subsonic::models::Album>, bool) {
	fetch_paginated_items_with(album_ids, offset, size, 25, |album_id| async move {
		let album = api.get_album(album_id).await.ok()?;
		if !subsonic_ctx.visibility.allows_album(&album) {
			return None;
		}
		Some(mapping::map_tidal_album_to_subsonic(
			&album,
			Some(subsonic_ctx),
			None,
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

	let mut subsonic_albums = Vec::with_capacity(size);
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
				let mut search_stream = stream::iter(lb_albums)
					.map(|lb| {
						let query = format!("{} {}", lb.album, lb.artist);
						async move { api.search(&query, 1, 0).await.ok() }
					})
					.buffered(50);

				let mut skipped = 0;
				while let Some(Some(search_res)) = search_stream.next().await {
					if let Some(item) = search_res.albums.and_then(|a| a.items.into_iter().next()) {
						if !subsonic_ctx.visibility.allows_album(&item) {
							continue;
						}
						if skipped < offset {
							skipped += 1;
							continue;
						}

						subsonic_albums.push(
							crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
								&item,
								Some(&subsonic_ctx),
								None,
							),
						);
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
			subsonic_albums = ALBUM_CACHE
				.iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(&album.1))
				.sample(&mut rng, size)
				.into_iter()
				.map(|album| {
					crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
						&album.1,
						Some(&subsonic_ctx),
						None,
					)
				})
				.collect();
		} else if effective_type == "byYear" {
			let descending = matches!(
				(list_query.from_year, list_query.to_year),
				(Some(from), Some(to)) if from > to
			);
			let mut albums: Vec<_> = ALBUM_CACHE
				.iter()
				.filter_map(|album| {
					if !subsonic_ctx.visibility.allows_album(&album.1) {
						return None;
					}
					let year = mapping::extract_year(album.1.release_date.as_deref());
					if album_matches_year_filter(year, list_query.from_year, list_query.to_year) {
						Some((year.unwrap_or_default(), album))
					} else {
						None
					}
				})
				.collect();

			albums.sort_unstable_by(|(year_a, album_a), (year_b, album_b)| {
				let ord = if descending {
					year_b.cmp(year_a)
				} else {
					year_a.cmp(year_b)
				};
				ord.then_with(|| album_a.0.cmp(&album_b.0))
			});

			subsonic_albums = albums
				.into_iter()
				.skip(offset as usize)
				.take(size)
				.map(|(_, album)| {
					crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
						&album.1,
						Some(&subsonic_ctx),
						None,
					)
				})
				.collect();
		} else if effective_type == "newest" {
			let mut albums: Vec<_> = ALBUM_CACHE
				.iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(&album.1))
				.collect();
			albums.sort_unstable_by(|a, b| {
				b.1.release_date
					.as_deref()
					.unwrap_or("")
					.cmp(a.1.release_date.as_deref().unwrap_or(""))
					.then_with(|| a.0.cmp(&b.0))
			});

			subsonic_albums = albums
				.into_iter()
				.skip(offset as usize)
				.take(size)
				.map(|album| {
					crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
						&album.1,
						Some(&subsonic_ctx),
						None,
					)
				})
				.collect();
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
				let parsed_album_ids: Vec<i64> = album_ids
					.into_iter()
					.filter_map(|id_str| id_str.parse::<i64>().ok())
					.collect();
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
						subsonic_albums = fav_albums
							.items
							.into_iter()
							.map(|fav| fav.item)
							.filter(|album| ctx_ref.visibility.allows_album(album))
							.skip(offset as usize)
							.take(size)
							.map(|album| {
								mapping::map_tidal_album_to_subsonic(&album, Some(ctx_ref), None)
							})
							.collect();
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
			let mut albums: Vec<_> = ALBUM_CACHE
				.iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(&album.1))
				.map(|album| album.1)
				.collect();
			sort_albums_alphabetical_by_name(&mut albums);

			subsonic_albums = albums
				.into_iter()
				.skip(offset as usize)
				.take(size)
				.map(|album| {
					mapping::map_tidal_album_to_subsonic(&album, Some(&subsonic_ctx), None)
				})
				.collect();
		} else if effective_type == "alphabeticalByArtist" {
			let mut albums: Vec<_> = ALBUM_CACHE
				.iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(&album.1))
				.map(|album| album.1)
				.collect();
			sort_albums_alphabetical_by_artist(&mut albums);

			subsonic_albums = albums
				.into_iter()
				.skip(offset as usize)
				.take(size)
				.map(|album| {
					mapping::map_tidal_album_to_subsonic(&album, Some(&subsonic_ctx), None)
				})
				.collect();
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
				let track_album_ids =
					crate::util::fetch_concurrently(scrobbles, 25, |scrobble| async move {
						let track_id = scrobble.track_id.parse::<i64>().ok()?;
						let track = api.get_track(track_id).await.ok()?;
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

use crate::api::error::AppError;
use crate::api::subsonic::response::ApiResult;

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
		all_tracks.extend(page.items);

		if received == 0 {
			break;
		}
		if let Some(total) = total {
			if all_tracks.len() >= total {
				break;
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
		crate::tidal::models::SearchResultItems<crate::tidal::models::entities::Album>,
		crate::tidal::error::TidalError,
	>,
	singles_res: Result<
		crate::tidal::models::SearchResultItems<crate::tidal::models::entities::Album>,
		crate::tidal::error::TidalError,
	>,
) -> Vec<crate::tidal::models::entities::Album> {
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
) -> Vec<crate::tidal::models::entities::Album> {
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
			let mut resp = SubsonicResponseWrapper::ok();

			let album_id = query
				.id
				.parse::<i64>()
				.map_err(|_| AppError::BadRequest("Invalid album ID".into()))?;

			let tidal_album = api.get_album(album_id).await?;
			if !subsonic_ctx.visibility.allows_album(&tidal_album) {
				return Err(AppError::NotFound("Album not found".into()));
			}
			let songs: Vec<_> = fetch_all_album_tracks(api, album_id)
				.await
				.into_iter()
				.filter(|track| subsonic_ctx.visibility.allows_track(track))
				.map(|track| {
					crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
						&track,
						Some(&subsonic_ctx),
						Some(&tidal_album),
						None,
					)
				})
				.collect();

			let mut subsonic_album = crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
				&tidal_album,
				Some(&subsonic_ctx),
				None,
			);
			subsonic_album.song_count = songs.len() as i32;
			subsonic_album.duration = songs.iter().map(|song| song.duration).sum();
			subsonic_album.song = Some(songs);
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
			let mut resp = SubsonicResponseWrapper::ok();

			let artist_id = query
				.id
				.parse::<i64>()
				.map_err(|_| AppError::BadRequest("Invalid artist ID".into()))?;

			let tidal_artist = api.get_artist(artist_id).await?;
			if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
				return Err(AppError::NotFound("Artist not found".into()));
			}
			let albums: Vec<_> = fetch_artist_discography(api, artist_id)
				.await
				.into_iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(album))
				.map(|tidal_album| {
					mapping::map_tidal_album_to_subsonic(
						&tidal_album,
						Some(&subsonic_ctx),
						Some(std::slice::from_ref(&tidal_artist)),
					)
				})
				.collect();

			let mut subsonic_artist = crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
				&tidal_artist,
				Some(&subsonic_ctx),
			);
			subsonic_artist.album_count = albums.len() as i32;
			subsonic_artist.album = Some(albums);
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
			let mut resp = SubsonicResponseWrapper::ok();

			let track_id = query
				.id
				.parse::<i64>()
				.map_err(|_| AppError::BadRequest("Invalid track ID".into()))?;

			let track = api.get_track(track_id).await?;
			if !subsonic_ctx.visibility.allows_track(&track) {
				return Err(AppError::NotFound("Song not found".into()));
			}
			resp.response.song = Some(crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
				&track,
				Some(&subsonic_ctx),
				None,
				None,
			));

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
	let mut resp = SubsonicResponseWrapper::ok();

	if query.id == "1" {
		let mut children = Vec::new();

		let mut artists: Vec<_> = ARTIST_CACHE.iter().collect();
		artists.sort_unstable_by(|a, b| a.1.name.cmp(&b.1.name));

		for artist_entry in artists {
			if !subsonic_ctx.visibility.allows_artist(&artist_entry.1) {
				continue;
			}
			let artist = crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
				&artist_entry.1,
				Some(&subsonic_ctx),
			);
			children.push(Child::from_artist(artist, "1"));
		}
		resp.response.directory = Some(Directory {
			id: "1".to_string(),
			parent: None,
			name: "Tidal".to_string(),
			child: Some(children),
		});
		return SubsonicResponder(resp);
	}

	if let Ok(num_id) = query.id.parse::<i64>() {
		let folder_id = query.0.id;
		if let Ok(tidal_album) = api.get_album(num_id).await {
			if !subsonic_ctx.visibility.allows_album(&tidal_album) {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					70,
					"Directory not found",
				));
			}
			let children: Vec<_> = fetch_all_album_tracks(api, num_id)
				.await
				.into_iter()
				.filter(|track| subsonic_ctx.visibility.allows_track(track))
				.map(|track| {
					let song = crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
						&track,
						Some(&subsonic_ctx),
						Some(&tidal_album),
						None,
					);
					Child::from_song(song, &folder_id)
				})
				.collect();
			resp.response.directory = Some(Directory {
				id: folder_id,
				parent: None,
				name: tidal_album.title,
				child: Some(children),
			});
			return SubsonicResponder(resp);
		}

		if let Ok(tidal_artist) = api.get_artist(num_id).await {
			if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					70,
					"Directory not found",
				));
			}
			let children: Vec<_> = fetch_artist_discography(api, num_id)
				.await
				.into_iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(album))
				.map(|tidal_album| {
					let album = crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
						&tidal_album,
						Some(&subsonic_ctx),
						Some(std::slice::from_ref(&tidal_artist)),
					);
					Child::from_album(album, &folder_id)
				})
				.collect();
			resp.response.directory = Some(Directory {
				id: folder_id,
				parent: Some("1".to_string()),
				name: tidal_artist.name,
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

		let mut by_artist = vec![
			make_album(1, "Second", Some("daft punk"), None),
			make_album(2, "First", Some("Daft Punk"), None),
			make_album(3, "Solo", None, Some(&["Aphex Twin"])),
			make_album(4, "Last", Some("Radiohead"), None),
		];
		sort_albums_alphabetical_by_artist(&mut by_artist);
		let by_artist_ids: Vec<i64> = by_artist.iter().map(|a| a.id).collect();
		assert_eq!(by_artist_ids, vec![3, 2, 1, 4]);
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
}
