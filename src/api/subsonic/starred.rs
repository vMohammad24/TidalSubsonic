use actix_web::{Responder, web};
use serde::Deserialize;

use crate::api::subsonic::browsing::LibraryQuery;
use crate::api::subsonic::mapping::{
	format_date, map_tidal_album_into_subsonic_with_starred, map_tidal_album_ref_with_starred,
	map_tidal_artist_into_subsonic_with_starred, map_tidal_artist_ref_with_starred,
	map_tidal_track_into_subsonic_with_starred, map_tidal_track_ref_with_starred,
};
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{Starred, SubsonicResponseWrapper};
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::DbManager;
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE, collect_pages};
use crate::tidal::error::TidalError;
use crate::tidal::models::FavoriteItem;
use crate::util::http_client::QsQuery;

fn visible_favorites<T>(
	result: Result<Vec<FavoriteItem<T>>, TidalError>,
	kind: &'static str,
	visible: impl Fn(&T) -> bool,
) -> Vec<FavoriteItem<T>> {
	let mut items = result.unwrap_or_else(|error| {
		tracing::warn!(kind, %error, "Failed to fetch Tidal favorites");
		Vec::new()
	});
	items.retain(|favorite| visible(&favorite.item));
	items.sort_unstable_by(|a, b| b.created.cmp(&a.created));
	items
}

fn favorite_date(created: &str, cached: Option<String>) -> Option<String> {
	let date = format_date(Some(created));
	if date.is_empty() { cached } else { Some(date) }
}

pub(super) fn map_favorite_albums(
	albums: Vec<FavoriteItem<crate::tidal::models::Album>>,
	ctx: &SubsonicContext,
) -> Vec<super::models::Album> {
	let lookup = ctx.starred_lookup();
	let starred = lookup.read();
	albums
		.into_iter()
		.map(|fav| {
			let mut album = if ALBUM_CACHE.contains_key(&fav.item.id) {
				map_tidal_album_into_subsonic_with_starred(fav.item, &starred, None)
			} else {
				map_tidal_album_ref_with_starred(&fav.item.into_cached_arc(), &starred, None)
			};
			album.starred = favorite_date(&fav.created, album.starred);
			album
		})
		.collect()
}

pub async fn get_starred(
	query: QsQuery<LibraryQuery>,
	req: actix_web::HttpRequest,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	if let Some(error) = query.music_folder_id.error() {
		return error;
	}
	let api = &subsonic_ctx.tidal_api;

	if subsonic_ctx.use_favorites {
		let ctx_ref = &*subsonic_ctx;
		let starred_lookup = ctx_ref.starred_lookup();
		let starred_ref = &starred_lookup;

		let songs_fut = async {
			let track_ids = db
				.get_local_favorite_tracks(&subsonic_ctx.user)
				.await
				.unwrap_or_default();
			crate::util::fetch_concurrently(track_ids, 8, |id_str| async move {
				let id = id_str
					.parse::<i64>()
					.map_err(
						|e| tracing::error!(track_id = %id_str, error = ?e, "Failed to parse favorited track ID"),
					)
					.ok()?;
				let track = api
					.get_track_arc(id)
					.await
					.map_err(
						|e| tracing::warn!(track_id = %id, error = ?e, "Failed to fetch favorited track"),
					)
					.ok()?;
				if !ctx_ref.visibility.allows_track(&track) {
					return None;
				}
				let starred = starred_ref.read();
				Some(map_tidal_track_ref_with_starred(
					&track, &starred, None, None,
				))
			})
			.await
		};

		let albums_fut = async {
			let album_ids = db
				.get_local_favorite_albums(&subsonic_ctx.user)
				.await
				.unwrap_or_default();
			crate::util::fetch_concurrently(album_ids, 8, |id_str| async move {
				let id = id_str
					.parse::<i64>()
					.map_err(
						|e| tracing::error!(album_id = %id_str, error = ?e, "Failed to parse favorited album ID"),
					)
					.ok()?;
				let album = api
					.get_album_arc(id)
					.await
					.map_err(
						|e| tracing::warn!(album_id = %id, error = ?e, "Failed to fetch favorited album"),
					)
					.ok()?;
				if !ctx_ref.visibility.allows_album(&album) {
					return None;
				}
				let starred = starred_ref.read();
				Some(map_tidal_album_ref_with_starred(&album, &starred, None))
			})
			.await
		};

		let artists_fut = async {
			let artist_ids = db
				.get_local_favorite_artists(&subsonic_ctx.user)
				.await
				.unwrap_or_default();
			crate::util::fetch_concurrently(artist_ids, 8, |id_str| async move {
				let id = id_str
					.parse::<i64>()
					.map_err(
						|e| tracing::error!(artist_id = %id_str, error = ?e, "Failed to parse favorited artist ID"),
					)
					.ok()?;
				let artist = api
					.get_artist_arc(id)
					.await
					.map_err(
						|e| tracing::warn!(artist_id = %id, error = ?e, "Failed to fetch favorited artist"),
					)
					.ok()?;
				if !ctx_ref.visibility.allows_artist(&artist) {
					return None;
				}
				let starred = starred_ref.read();
				Some(map_tidal_artist_ref_with_starred(&artist, &starred))
			})
			.await
		};

		let (songs, albums, artists) = futures_util::join!(songs_fut, albums_fut, artists_fut);

		let starred_node = Starred {
			song: songs,
			album: albums,
			artist: artists,
		};

		let mut resp = SubsonicResponseWrapper::ok();
		if req.path().contains("getStarred2") {
			resp.response.starred2 = Some(starred_node);
		} else {
			resp.response.starred = Some(starred_node);
		}
		resp.enrich(&subsonic_ctx).await;
		return SubsonicResponder(resp);
	}

	if let Some(user_id) = api.user_id() {
		let (tracks, albums, artists) = tokio::join!(
			collect_pages(|limit, offset| api.get_favorite_tracks(user_id, limit, offset)),
			collect_pages(|limit, offset| api.get_favorite_albums(user_id, limit, offset)),
			collect_pages(|limit, offset| api.get_favorite_artists(user_id, limit, offset)),
		);

		let tracks = visible_favorites(tracks, "tracks", |t| {
			subsonic_ctx.visibility.allows_track(t)
		});
		let albums = visible_favorites(albums, "albums", |a| {
			subsonic_ctx.visibility.allows_album(a)
		});
		let artists = visible_favorites(artists, "artists", |a| {
			subsonic_ctx.visibility.allows_artist(a)
		});

		let starred_lookup = subsonic_ctx.starred_lookup();
		let starred = starred_lookup.read();
		let songs = tracks
			.into_iter()
			.map(|fav| {
				let mut song = if TRACK_CACHE.contains_key(&fav.item.id) {
					map_tidal_track_into_subsonic_with_starred(fav.item, &starred, None, None)
				} else {
					map_tidal_track_ref_with_starred(
						&fav.item.into_cached_arc(),
						&starred,
						None,
						None,
					)
				};
				song.starred = favorite_date(&fav.created, song.starred);
				song
			})
			.collect();
		let artists = artists
			.into_iter()
			.map(|fav| {
				let mut artist = if ARTIST_CACHE.contains_key(&fav.item.id) {
					map_tidal_artist_into_subsonic_with_starred(fav.item, &starred)
				} else {
					map_tidal_artist_ref_with_starred(&fav.item.into_cached_arc(), &starred)
				};
				artist.starred = favorite_date(&fav.created, artist.starred);
				artist
			})
			.collect();

		drop(starred);
		let albums = map_favorite_albums(albums, &subsonic_ctx);

		let starred_node = Starred {
			song: songs,
			album: albums,
			artist: artists,
		};

		let mut resp = SubsonicResponseWrapper::ok();
		if req.path().contains("getStarred2") {
			resp.response.starred2 = Some(starred_node);
		} else {
			resp.response.starred = Some(starred_node);
		}
		resp.enrich(&subsonic_ctx).await;
		SubsonicResponder(resp)
	} else {
		tracing::error!("user_id is None in client session");
		SubsonicResponder(SubsonicResponseWrapper::error(
			0,
			"Tidal user_id is missing from session",
		))
	}
}

#[derive(Debug, Deserialize)]
pub struct StarQuery {
	#[serde(
		default,
		deserialize_with = "crate::util::http_client::deserialize_list"
	)]
	pub id: Option<Vec<String>>,
	#[serde(
		rename = "albumId",
		default,
		deserialize_with = "crate::util::http_client::deserialize_list"
	)]
	pub album_id: Option<Vec<String>>,
	#[serde(
		rename = "artistId",
		default,
		deserialize_with = "crate::util::http_client::deserialize_list"
	)]
	pub artist_id: Option<Vec<String>>,
}

fn parse_star_ids_owned(raw: Option<Vec<String>>) -> Vec<(String, i64)> {
	let Some(items) = raw else {
		return Vec::new();
	};
	if items.is_empty() {
		return Vec::new();
	}
	if items.len() == 1 {
		let mut items = items;
		let raw_id = items.swap_remove(0);
		let trimmed = raw_id.trim();
		let Ok(parsed) = trimmed.parse::<i64>() else {
			return Vec::new();
		};
		let owned = if trimmed.len() == raw_id.len() {
			raw_id
		} else {
			trimmed.to_string()
		};
		return vec![(owned, parsed)];
	}
	let mut seen = std::collections::HashSet::with_capacity(items.len());
	let mut out = Vec::with_capacity(items.len());
	for raw_id in items {
		let trimmed = raw_id.trim();
		if let Ok(parsed) = trimmed.parse::<i64>()
			&& seen.insert(parsed)
		{
			let owned = if trimmed.len() == raw_id.len() {
				raw_id
			} else {
				trimmed.to_string()
			};
			out.push((owned, parsed));
		}
	}
	out
}

pub async fn star(
	query: QsQuery<StarQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let StarQuery {
		id,
		album_id,
		artist_id,
	} = query.into_inner();
	let track_ids = parse_star_ids_owned(id);
	let album_ids = parse_star_ids_owned(album_id);
	let artist_ids = parse_star_ids_owned(artist_id);

	if track_ids.is_empty() && album_ids.is_empty() && artist_ids.is_empty() {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Missing or invalid required parameter 'id', 'albumId', or 'artistId'",
		));
	}

	if subsonic_ctx.use_favorites {
		let now = chrono::Utc::now().to_rfc3339();
		let track_refs: Vec<&str> = track_ids.iter().map(|(s, _)| s.as_str()).collect();
		let album_refs: Vec<&str> = album_ids.iter().map(|(s, _)| s.as_str()).collect();
		let artist_refs: Vec<&str> = artist_ids.iter().map(|(s, _)| s.as_str()).collect();

		let (tracks_res, albums_res, artists_res) = tokio::join!(
			db.star_tracks_local_batch(&subsonic_ctx.user, &track_refs),
			db.star_albums_local_batch(&subsonic_ctx.user, &album_refs),
			db.star_artists_local_batch(&subsonic_ctx.user, &artist_refs),
		);

		let mut starred_numeric_ids =
			Vec::with_capacity(track_ids.len() + album_ids.len() + artist_ids.len());
		match tracks_res {
			Ok(()) => starred_numeric_ids.extend(track_ids.iter().map(|&(_, id)| id)),
			Err(error) => tracing::warn!(
				user = %subsonic_ctx.user,
				count = track_ids.len(),
				error = %error,
				"Failed to star local tracks"
			),
		}
		match albums_res {
			Ok(()) => starred_numeric_ids.extend(album_ids.iter().map(|&(_, id)| id)),
			Err(error) => tracing::warn!(
				user = %subsonic_ctx.user,
				count = album_ids.len(),
				error = %error,
				"Failed to star local albums"
			),
		}
		match artists_res {
			Ok(()) => starred_numeric_ids.extend(artist_ids.iter().map(|&(_, id)| id)),
			Err(error) => tracing::warn!(
				user = %subsonic_ctx.user,
				count = artist_ids.len(),
				error = %error,
				"Failed to star local artists"
			),
		}
		crate::tidal::favorites::add_local_favorites_str(
			&subsonic_ctx.user,
			&starred_numeric_ids,
			&now,
		);
	} else {
		let api = &subsonic_ctx.tidal_api;

		for &(_, id) in &track_ids {
			if let Err(error) = api.add_favorite_track(id).await {
				tracing::warn!(
					user = %subsonic_ctx.user,
					track_id = id,
					error = %error,
					"Failed to add Tidal favorite track"
				);
			}
		}

		for &(_, album_id) in &album_ids {
			if let Err(error) = api.add_favorite_album(album_id).await {
				tracing::warn!(
					user = %subsonic_ctx.user,
					album_id,
					error = %error,
					"Failed to add Tidal favorite album"
				);
			}
		}

		for &(_, artist_id) in &artist_ids {
			if let Err(error) = api.add_favorite_artist(artist_id).await {
				tracing::warn!(
					user = %subsonic_ctx.user,
					artist_id,
					error = %error,
					"Failed to add Tidal favorite artist"
				);
			}
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

pub async fn unstar(
	query: QsQuery<StarQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let StarQuery {
		id,
		album_id,
		artist_id,
	} = query.into_inner();
	let track_ids = parse_star_ids_owned(id);
	let album_ids = parse_star_ids_owned(album_id);
	let artist_ids = parse_star_ids_owned(artist_id);

	if track_ids.is_empty() && album_ids.is_empty() && artist_ids.is_empty() {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Missing or invalid required parameter 'id', 'albumId', or 'artistId'",
		));
	}

	if subsonic_ctx.use_favorites {
		let track_refs: Vec<&str> = track_ids.iter().map(|(s, _)| s.as_str()).collect();
		let album_refs: Vec<&str> = album_ids.iter().map(|(s, _)| s.as_str()).collect();
		let artist_refs: Vec<&str> = artist_ids.iter().map(|(s, _)| s.as_str()).collect();

		let (tracks_res, albums_res, artists_res) = tokio::join!(
			db.unstar_tracks_local_batch(&subsonic_ctx.user, &track_refs),
			db.unstar_albums_local_batch(&subsonic_ctx.user, &album_refs),
			db.unstar_artists_local_batch(&subsonic_ctx.user, &artist_refs),
		);

		let mut unstarred_numeric_ids =
			Vec::with_capacity(track_ids.len() + album_ids.len() + artist_ids.len());
		match tracks_res {
			Ok(()) => unstarred_numeric_ids.extend(track_ids.iter().map(|&(_, id)| id)),
			Err(error) => tracing::warn!(
				user = %subsonic_ctx.user,
				count = track_ids.len(),
				error = %error,
				"Failed to unstar local tracks"
			),
		}
		match albums_res {
			Ok(()) => unstarred_numeric_ids.extend(album_ids.iter().map(|&(_, id)| id)),
			Err(error) => tracing::warn!(
				user = %subsonic_ctx.user,
				count = album_ids.len(),
				error = %error,
				"Failed to unstar local albums"
			),
		}
		match artists_res {
			Ok(()) => unstarred_numeric_ids.extend(artist_ids.iter().map(|&(_, id)| id)),
			Err(error) => tracing::warn!(
				user = %subsonic_ctx.user,
				count = artist_ids.len(),
				error = %error,
				"Failed to unstar local artists"
			),
		}
		crate::tidal::favorites::remove_local_favorites(&subsonic_ctx.user, &unstarred_numeric_ids);
	} else {
		let api = &subsonic_ctx.tidal_api;

		for &(_, id) in &track_ids {
			if let Err(error) = api.remove_favorite_track(id).await {
				tracing::warn!(
					user = %subsonic_ctx.user,
					track_id = id,
					error = %error,
					"Failed to remove Tidal favorite track"
				);
			}
		}

		for &(_, album_id) in &album_ids {
			if let Err(error) = api.remove_favorite_album(album_id).await {
				tracing::warn!(
					user = %subsonic_ctx.user,
					album_id,
					error = %error,
					"Failed to remove Tidal favorite album"
				);
			}
		}

		for &(_, artist_id) in &artist_ids {
			if let Err(error) = api.remove_favorite_artist(artist_id).await {
				tracing::warn!(
					user = %subsonic_ctx.user,
					artist_id,
					error = %error,
					"Failed to remove Tidal favorite artist"
				);
			}
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn remote_favorites_use_the_upstream_timestamp_even_before_preload() {
		assert_eq!(
			favorite_date("2025-12-10T13:00:00Z", None).as_deref(),
			Some("2025-12-10T13:00:00+00:00")
		);
		assert_eq!(
			favorite_date("", Some("existing".into())).as_deref(),
			Some("existing")
		);
		let raw = ["2024", "2026", "2025"]
			.into_iter()
			.enumerate()
			.map(|(item, created)| FavoriteItem {
				item,
				created: created.into(),
			})
			.collect();
		let visible = visible_favorites(Ok(raw), "track", |&item| item != 1);
		assert_eq!(
			visible.iter().map(|fav| fav.item).collect::<Vec<_>>(),
			[2, 0]
		);
	}

	#[test]
	fn test_star_query_multi_value_parsing() {
		let qs = "u=alice&v=1.16.1&id=101&id=202&id=101&albumId=301&albumId=302&artistId=401,402";
		let query: StarQuery = serde_qs::from_str(qs).unwrap();
		assert_eq!(
			parse_star_ids_owned(query.id),
			vec![("101".to_string(), 101), ("202".to_string(), 202)]
		);
		assert_eq!(
			parse_star_ids_owned(query.album_id),
			vec![("301".to_string(), 301), ("302".to_string(), 302)]
		);
		assert_eq!(
			parse_star_ids_owned(query.artist_id),
			vec![("401".to_string(), 401), ("402".to_string(), 402)]
		);

		let single: StarQuery =
			serde_qs::from_str("id=555&albumId=not_a_number&artistId=777").unwrap();
		assert_eq!(
			parse_star_ids_owned(single.id),
			vec![("555".to_string(), 555)]
		);
		assert!(parse_star_ids_owned(single.album_id).is_empty());
		assert_eq!(
			parse_star_ids_owned(single.artist_id),
			vec![("777".to_string(), 777)]
		);

		let empty: StarQuery = serde_qs::from_str("u=alice&v=1.16.1").unwrap();
		assert!(parse_star_ids_owned(empty.id).is_empty());
		assert!(parse_star_ids_owned(empty.album_id).is_empty());
		assert!(parse_star_ids_owned(empty.artist_id).is_empty());
	}
}
