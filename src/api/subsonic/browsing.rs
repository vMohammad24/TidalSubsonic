use crate::api::listenbrainz::LISTENBRAINZ_CLIENT;
use crate::api::subsonic::models::{
	AlbumList, Artist, Child, Directory, Index, Indexes, InternetRadioStations, MusicFolder,
	MusicFolders, SimilarSongs, SubsonicResponseWrapper, TopSongs,
};
use crate::api::subsonic::response::SubsonicResponder;
use crate::api::subsonic::{mapping, middleware::SubsonicContext};
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE};
use crate::tidal::manager::TidalClientManager;
use actix_web::{Responder, web};
use chrono::Datelike;
use futures_util::{StreamExt, stream};
use rand::seq::IteratorRandom;
use regex::Regex;
use serde::Deserialize;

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
	query: web::Query<TopSongsQuery>,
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
	query: web::Query<IdQuery>,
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
	query: web::Query<IdQuery>,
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
}

pub async fn get_artist_info(
	req: actix_web::HttpRequest,
	query: web::Query<GetArtistInfoQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	let is_v2 = req.path().contains("getArtistInfo2");
	let mut resp = SubsonicResponseWrapper::ok();
	let api = &subsonic_ctx.tidal_api;

	if let Ok(artist_id) = query.id.parse::<i64>()
		&& let Ok(artist) = api.get_artist(artist_id).await
		&& subsonic_ctx.visibility.allows_artist(&artist)
	{
		let mut bio_str = None;
		if let Ok(bio) = api.get_artist_bio(artist_id).await {
			static RE_TAGS: std::sync::LazyLock<Regex> =
				std::sync::LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
			static RE_WIMP: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
				Regex::new(r"\[wimpLink.*?\](.*?)\[/wimpLink\]").unwrap()
			});
			static RE_FOOTER: std::sync::LazyLock<Regex> =
				std::sync::LazyLock::new(|| Regex::new(r"~.*$").unwrap());

			let cleaned = RE_TAGS.replace_all(&bio.text, "");
			let cleaned = RE_WIMP.replace_all(&cleaned, "$1");
			let cleaned = RE_FOOTER.replace_all(&cleaned, "");

			bio_str = Some(cleaned.trim().to_string());
		}

		let mut similar_artists = Vec::new();
		if let Ok(similars) = api.get_similar_artists(artist_id, 20, 0).await {
			for a in similars
				.items
				.into_iter()
				.filter(|artist| subsonic_ctx.visibility.allows_artist(artist))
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

pub async fn get_random_songs(
	query: web::Query<RandomSongsQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	let q = query.into_inner();
	let size = q.size.unwrap_or(10).clamp(1, 500);
	let genre = q.genre.as_deref().unwrap_or("16");

	let mut response = SubsonicResponseWrapper::ok();

	let api = &subsonic_ctx.tidal_api;
	let random_songs = if let Ok(tracks_result) = api
		.get_genre_tracks(genre, std::cmp::max(size * 2, 50), 0)
		.await
	{
		let mut tracks = tracks_result.items;
		tracks.sort_by_key(|t| t.id.wrapping_mul(123456789) % 100);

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
	} else {
		Vec::new()
	};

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
	query: web::Query<SongsByGenreQuery>,
	subsonic_ctx: web::ReqData<SubsonicContext>,
) -> impl Responder {
	let Some(genre) = &query.genre else {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Missing parameter 'genre'",
		));
	};
	let count = query.count.unwrap_or(20).clamp(1, 500);
	let offset = query.offset.unwrap_or(0);

	let mut response = SubsonicResponseWrapper::ok();

	let api = &subsonic_ctx.tidal_api;
	let genre_songs = if let Ok(tracks_result) = api.get_genre_tracks(genre, count, offset).await {
		tracks_result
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
			.collect()
	} else {
		Vec::new()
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

pub async fn get_album_list(
	list_query: web::Query<AlbumListQuery>,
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
		} else {
			let mut albums: Vec<_> = ALBUM_CACHE.iter().collect();
			albums.sort_unstable_by(|a, b| a.0.cmp(&b.0));

			subsonic_albums = albums
				.into_iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(&album.1))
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

pub async fn get_album(
	query: web::Query<IdQuery>,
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
			let mut songs = Vec::new();
			if let Ok(tracks) = api.get_album_tracks(album_id, 50, 0).await {
				for track in tracks
					.items
					.into_iter()
					.filter(|track| subsonic_ctx.visibility.allows_track(track))
				{
					songs.push(crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
						&track,
						Some(&subsonic_ctx),
						Some(&tidal_album),
						None,
					));
				}
			}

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
	query: web::Query<IdQuery>,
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
			let mut albums = Vec::new();
			if let Ok(artist_albums) = api.get_artist_albums(artist_id, 50, 0).await
				&& let Ok(artist_singles) = api.get_artist_singles(artist_id, 50, 0).await
			{
				for tidal_album in mapping::dedupe_albums(
					artist_albums.items.into_iter().chain(artist_singles.items),
				)
				.into_iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(album))
				{
					albums.push(mapping::map_tidal_album_to_subsonic(
						&tidal_album,
						Some(&subsonic_ctx),
						Some(std::slice::from_ref(&tidal_artist)),
					));
				}
			}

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
	query: web::Query<IdQuery>,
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
	query: web::Query<IdQuery>,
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
		let folder_id = query.into_inner().id;
		if let Ok(tidal_album) = api.get_album(num_id).await {
			if !subsonic_ctx.visibility.allows_album(&tidal_album) {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					70,
					"Directory not found",
				));
			}
			let mut children = Vec::new();
			if let Ok(tracks) = api.get_album_tracks(num_id, 500, 0).await {
				for track in tracks
					.items
					.into_iter()
					.filter(|track| subsonic_ctx.visibility.allows_track(track))
				{
					let song = crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
						&track,
						Some(&subsonic_ctx),
						Some(&tidal_album),
						None,
					);
					children.push(Child::from_song(song, &folder_id));
				}
			}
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
			let mut children = Vec::new();
			if let Ok(artist_albums) = api.get_artist_albums(num_id, 500, 0).await
				&& let Ok(artist_singles) = api.get_artist_singles(num_id, 500, 0).await
			{
				for tidal_album in mapping::dedupe_albums(
					artist_albums.items.into_iter().chain(artist_singles.items),
				)
				.into_iter()
				.filter(|album| subsonic_ctx.visibility.allows_album(album))
				{
					let album = crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
						&tidal_album,
						Some(&subsonic_ctx),
						Some(std::slice::from_ref(&tidal_artist)),
					);
					children.push(Child::from_album(album, &folder_id));
				}
			}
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
}
