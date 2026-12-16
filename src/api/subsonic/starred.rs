use actix_web::{Responder, web};
use serde::Deserialize;

use crate::api::subsonic::mapping::{
	map_tidal_album_into_subsonic_with_starred, map_tidal_album_ref_with_starred,
	map_tidal_artist_into_subsonic_with_starred, map_tidal_artist_ref_with_starred,
	map_tidal_track_into_subsonic_with_starred, map_tidal_track_ref_with_starred,
};
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{Starred, SubsonicResponseWrapper};
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::DbManager;
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE};
use crate::util::http_client::QsQuery;

pub async fn get_starred(
	req: actix_web::HttpRequest,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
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
			crate::util::fetch_concurrently(track_ids, 50, |id_str| async move {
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
			crate::util::fetch_concurrently(album_ids, 50, |id_str| async move {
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
			crate::util::fetch_concurrently(artist_ids, 50, |id_str| async move {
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
		return SubsonicResponder(resp);
	}

	if let Some(user_id) = api.user_id() {
		let (fav_tracks_res, fav_albums_res, fav_artists_res) = tokio::join!(
			api.get_favorite_tracks(user_id, 5000, 0),
			api.get_favorite_albums(user_id, 500, 0),
			api.get_favorite_artists(user_id, 500, 0),
		);

		let starred_lookup = subsonic_ctx.starred_lookup();
		let starred = starred_lookup.read();

		let songs = match fav_tracks_res {
			Ok(mut fav_tracks) => {
				if !subsonic_ctx.visibility.is_empty() {
					fav_tracks
						.items
						.retain(|fav| subsonic_ctx.visibility.allows_track(&fav.item));
				}
				fav_tracks
					.items
					.sort_unstable_by(|a, b| b.created.cmp(&a.created));
				let mut out = Vec::with_capacity(fav_tracks.items.len());
				for fav in fav_tracks.items {
					let track = fav.item;
					if !TRACK_CACHE.contains_key(&track.id) {
						let cached = track.into_cached_arc();
						out.push(map_tidal_track_ref_with_starred(
							&cached, &starred, None, None,
						));
					} else {
						out.push(map_tidal_track_into_subsonic_with_starred(
							track, &starred, None, None,
						));
					}
				}
				out
			}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					error = %error,
					"Failed to fetch Tidal favorite tracks"
				);
				Vec::new()
			}
		};

		let albums = match fav_albums_res {
			Ok(fav_albums) => {
				let mut out = Vec::with_capacity(fav_albums.items.len());
				for fav in fav_albums.items {
					let tidal_album = fav.item;
					if !subsonic_ctx.visibility.allows_album(&tidal_album) {
						continue;
					}
					if !ALBUM_CACHE.contains_key(&tidal_album.id) {
						let cached = tidal_album.into_cached_arc();
						out.push(map_tidal_album_ref_with_starred(&cached, &starred, None));
					} else {
						out.push(map_tidal_album_into_subsonic_with_starred(
							tidal_album,
							&starred,
							None,
						));
					}
				}
				out
			}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					error = %error,
					"Failed to fetch Tidal favorite albums"
				);
				Vec::new()
			}
		};

		let artists = match fav_artists_res {
			Ok(fav_artists) => {
				let mut out = Vec::with_capacity(fav_artists.items.len());
				for fav in fav_artists.items {
					let tidal_artist = fav.item;
					if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
						continue;
					}
					if !ARTIST_CACHE.contains_key(&tidal_artist.id) {
						let cached = tidal_artist.into_cached_arc();
						out.push(map_tidal_artist_ref_with_starred(&cached, &starred));
					} else {
						out.push(map_tidal_artist_into_subsonic_with_starred(
							tidal_artist,
							&starred,
						));
					}
				}
				out
			}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					error = %error,
					"Failed to fetch Tidal favorite artists"
				);
				Vec::new()
			}
		};

		drop(starred);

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

		// Single values and invalid entries filtered out cleanly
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

		// Missing all IDs
		let empty: StarQuery = serde_qs::from_str("u=alice&v=1.16.1").unwrap();
		assert!(parse_star_ids_owned(empty.id).is_empty());
		assert!(parse_star_ids_owned(empty.album_id).is_empty());
		assert!(parse_star_ids_owned(empty.artist_id).is_empty());
	}
}
