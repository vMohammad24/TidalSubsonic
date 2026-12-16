use actix_web::{Responder, web};
use serde::Deserialize;

use crate::api::subsonic::models::SubsonicResponseWrapper;
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::DbManager;
use crate::util::http_client::QsQuery;

pub async fn get_starred(
	req: actix_web::HttpRequest,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();

	let api = &subsonic_ctx.tidal_api;

	if subsonic_ctx.use_favorites {
		let api_clone = api;
		let ctx_clone = &*subsonic_ctx;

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
				let track = api_clone
					.get_track(id)
					.await
					.map_err(
						|e| tracing::warn!(track_id = %id, error = ?e, "Failed to fetch favorited track"),
					)
					.ok()?;
				if !ctx_clone.visibility.allows_track(&track) {
					return None;
				}
				Some(crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
					&track,
					Some(ctx_clone),
					None,
					None,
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
				let album = api_clone
					.get_album(id)
					.await
					.map_err(
						|e| tracing::warn!(album_id = %id, error = ?e, "Failed to fetch favorited album"),
					)
					.ok()?;
				if !ctx_clone.visibility.allows_album(&album) {
					return None;
				}
				Some(crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
					&album,
					Some(ctx_clone),
					None,
				))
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
				let artist = api_clone
					.get_artist(id)
					.await
					.map_err(
						|e| tracing::warn!(artist_id = %id, error = ?e, "Failed to fetch favorited artist"),
					)
					.ok()?;
				if !ctx_clone.visibility.allows_artist(&artist) {
					return None;
				}
				Some(crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
					&artist,
					Some(ctx_clone),
				))
			})
			.await
		};

		let (songs, albums, artists) = futures_util::join!(songs_fut, albums_fut, artists_fut);

		let starred_node = crate::api::subsonic::models::Starred {
			song: songs,
			album: albums,
			artist: artists,
		};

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

		let mut songs = Vec::new();
		let mut albums = Vec::new();
		let mut artists = Vec::new();

		match fav_tracks_res {
			Ok(mut fav_tracks) => {
				fav_tracks
					.items
					.sort_unstable_by(|a, b| b.created.cmp(&a.created));
				for track in fav_tracks.items {
					if !subsonic_ctx.visibility.allows_track(&track.item) {
						continue;
					}
					songs.push(crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
						&track.item,
						Some(&subsonic_ctx),
						None,
						None,
					));
				}
			}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					error = %error,
					"Failed to fetch Tidal favorite tracks"
				);
			}
		}

		match fav_albums_res {
			Ok(fav_albums) => {
				for tidal_album in fav_albums.items {
					let tidal_album = tidal_album.item;
					if !subsonic_ctx.visibility.allows_album(&tidal_album) {
						continue;
					}
					albums.push(crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
						&tidal_album,
						Some(&subsonic_ctx),
						None,
					));
				}
			}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					error = %error,
					"Failed to fetch Tidal favorite albums"
				);
			}
		}

		match fav_artists_res {
			Ok(fav_artists) => {
				for tidal_artist in fav_artists.items {
					let tidal_artist = tidal_artist.item;
					if !subsonic_ctx.visibility.allows_artist(&tidal_artist) {
						continue;
					}
					artists.push(crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
						&tidal_artist,
						Some(&subsonic_ctx),
					));
				}
			}
			Err(error) => {
				tracing::warn!(
					user = %subsonic_ctx.user,
					error = %error,
					"Failed to fetch Tidal favorite artists"
				);
			}
		}

		let starred_node = crate::api::subsonic::models::Starred {
			song: songs,
			album: albums,
			artist: artists,
		};

		if req.path().contains("getStarred2") {
			resp.response.starred2 = Some(starred_node);
		} else {
			resp.response.starred = Some(starred_node);
		}
	} else {
		tracing::error!("user_id is None in client session");
		return SubsonicResponder(SubsonicResponseWrapper::error(
			0,
			"Tidal user_id is missing from session",
		));
	}

	SubsonicResponder(resp)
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

fn parse_star_ids(raw: &Option<Vec<String>>) -> Vec<(String, i64)> {
	let mut seen = std::collections::HashSet::new();
	raw.as_deref()
		.unwrap_or_default()
		.iter()
		.filter_map(|raw_id| {
			let trimmed = raw_id.trim();
			let parsed = trimmed.parse::<i64>().ok()?;
			seen.insert(parsed).then(|| (trimmed.to_string(), parsed))
		})
		.collect()
}

pub async fn star(
	query: QsQuery<StarQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let track_ids = parse_star_ids(&query.id);
	let album_ids = parse_star_ids(&query.album_id);
	let artist_ids = parse_star_ids(&query.artist_id);

	if track_ids.is_empty() && album_ids.is_empty() && artist_ids.is_empty() {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Missing or invalid required parameter 'id', 'albumId', or 'artistId'",
		));
	}

	if subsonic_ctx.use_favorites {
		for (id_str, id) in &track_ids {
			match db.star_track_local(&subsonic_ctx.user, id_str).await {
				Ok(()) => {
					crate::tidal::favorites::add_local_favorite(
						&subsonic_ctx.user,
						*id,
						chrono::Utc::now().to_rfc3339(),
					);
				}
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						track_id = %id_str,
						error = %error,
						"Failed to star local track"
					);
				}
			}
		}
		for (id_str, id) in &album_ids {
			match db.star_album_local(&subsonic_ctx.user, id_str).await {
				Ok(()) => {
					crate::tidal::favorites::add_local_favorite(
						&subsonic_ctx.user,
						*id,
						chrono::Utc::now().to_rfc3339(),
					);
				}
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						album_id = %id_str,
						error = %error,
						"Failed to star local album"
					);
				}
			}
		}
		for (id_str, id) in &artist_ids {
			match db.star_artist_local(&subsonic_ctx.user, id_str).await {
				Ok(()) => {
					crate::tidal::favorites::add_local_favorite(
						&subsonic_ctx.user,
						*id,
						chrono::Utc::now().to_rfc3339(),
					);
				}
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						artist_id = %id_str,
						error = %error,
						"Failed to star local artist"
					);
				}
			}
		}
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
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let track_ids = parse_star_ids(&query.id);
	let album_ids = parse_star_ids(&query.album_id);
	let artist_ids = parse_star_ids(&query.artist_id);

	if track_ids.is_empty() && album_ids.is_empty() && artist_ids.is_empty() {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Missing or invalid required parameter 'id', 'albumId', or 'artistId'",
		));
	}

	if subsonic_ctx.use_favorites {
		for (id_str, id) in &track_ids {
			match db.unstar_track_local(&subsonic_ctx.user, id_str).await {
				Ok(()) => {
					crate::tidal::favorites::remove_local_favorite(&subsonic_ctx.user, *id);
				}
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						track_id = %id_str,
						error = %error,
						"Failed to unstar local track"
					);
				}
			}
		}
		for (id_str, id) in &album_ids {
			match db.unstar_album_local(&subsonic_ctx.user, id_str).await {
				Ok(()) => {
					crate::tidal::favorites::remove_local_favorite(&subsonic_ctx.user, *id);
				}
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						album_id = %id_str,
						error = %error,
						"Failed to unstar local album"
					);
				}
			}
		}
		for (id_str, id) in &artist_ids {
			match db.unstar_artist_local(&subsonic_ctx.user, id_str).await {
				Ok(()) => {
					crate::tidal::favorites::remove_local_favorite(&subsonic_ctx.user, *id);
				}
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						artist_id = %id_str,
						error = %error,
						"Failed to unstar local artist"
					);
				}
			}
		}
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
			parse_star_ids(&query.id),
			vec![("101".to_string(), 101), ("202".to_string(), 202)]
		);
		assert_eq!(
			parse_star_ids(&query.album_id),
			vec![("301".to_string(), 301), ("302".to_string(), 302)]
		);
		assert_eq!(
			parse_star_ids(&query.artist_id),
			vec![("401".to_string(), 401), ("402".to_string(), 402)]
		);

		// Single values and invalid entries filtered out cleanly
		let single: StarQuery =
			serde_qs::from_str("id=555&albumId=not_a_number&artistId=777").unwrap();
		assert_eq!(parse_star_ids(&single.id), vec![("555".to_string(), 555)]);
		assert!(parse_star_ids(&single.album_id).is_empty());
		assert_eq!(
			parse_star_ids(&single.artist_id),
			vec![("777".to_string(), 777)]
		);

		// Missing all IDs
		let empty: StarQuery = serde_qs::from_str("u=alice&v=1.16.1").unwrap();
		assert!(parse_star_ids(&empty.id).is_empty());
		assert!(parse_star_ids(&empty.album_id).is_empty());
		assert!(parse_star_ids(&empty.artist_id).is_empty());
	}
}
