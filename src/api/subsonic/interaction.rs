use std::borrow::Cow;

use crate::api::listenbrainz::{LISTENBRAINZ_CLIENT, ScrobbleTrack};
use crate::api::subsonic::mapping::map_tidal_track_into_subsonic_with_starred;
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{PlayQueue, SubsonicResponseWrapper};
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::{DbManager, PlayQueue as DbPlayQueue};
use crate::tidal::event_batch::PlaybackEvent;
use crate::util::http_client::QsQuery;
use actix_web::{Responder, web};
use serde::Deserialize;
use tracing::Instrument;

const UNIX_EPOCH_RFC3339: &str = "1970-01-01T00:00:00+00:00";

#[derive(Deserialize)]
pub struct SetRatingQuery {
	pub id: String,
	pub rating: i32,
}

#[derive(Debug, Deserialize)]
pub struct ScrobbleQuery {
	#[serde(
		default,
		deserialize_with = "crate::util::http_client::deserialize_list"
	)]
	pub id: Option<Vec<String>>,
	#[serde(
		default,
		deserialize_with = "crate::util::http_client::deserialize_list"
	)]
	pub time: Option<Vec<String>>,
	pub submission: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedScrobbleParams {
	ids: Vec<String>,
	times: Vec<Option<i64>>,
	submission: bool,
}

fn parse_scrobble_query(query: ScrobbleQuery) -> ParsedScrobbleParams {
	let ids = query.id.unwrap_or_default();
	let times = query
		.time
		.unwrap_or_default()
		.into_iter()
		.map(|raw| raw.parse::<i64>().ok().map(normalize_scrobble_timestamp))
		.collect();
	let submission = !query
		.submission
		.as_deref()
		.is_some_and(|v| v.trim().eq_ignore_ascii_case("false") || v.trim() == "0");
	ParsedScrobbleParams {
		ids,
		times,
		submission,
	}
}

fn normalize_scrobble_timestamp(ts: i64) -> i64 {
	if ts > 1_000_000_000_000 {
		ts / 1000
	} else {
		ts
	}
}

#[inline]
fn non_empty_trimmed_str(value: &str) -> Option<&str> {
	let trimmed = value.trim();
	if trimmed.is_empty() {
		None
	} else {
		Some(trimmed)
	}
}

#[inline]
fn into_non_empty_trimmed(value: String) -> Option<String> {
	let trimmed = value.trim();
	if trimmed.is_empty() {
		None
	} else if trimmed.len() == value.len() {
		Some(value)
	} else {
		Some(trimmed.to_string())
	}
}

fn resolve_track_artist_name(track: &crate::tidal::models::entities::Track) -> Option<&str> {
	non_empty_trimmed_str(&track.artist.name)
		.or_else(|| {
			track
				.artists
				.iter()
				.find_map(|artist| non_empty_trimmed_str(&artist.name))
		})
		.or_else(|| {
			track
				.album
				.artist
				.as_ref()
				.and_then(|artist| non_empty_trimmed_str(&artist.name))
		})
		.or_else(|| {
			track.album.artists.as_ref().and_then(|artists| {
				artists
					.iter()
					.find_map(|artist| non_empty_trimmed_str(&artist.name))
			})
		})
}

async fn resolve_scrobble_artist(
	api: &crate::tidal::api::TidalApi,
	track: &crate::tidal::models::entities::Track,
) -> Option<String> {
	if let Some(artist) = resolve_track_artist_name(track) {
		return Some(artist.to_string());
	}
	if track.album.id > 0
		&& let Ok(album) = api.get_album(track.album.id).await
	{
		return album
			.artist
			.as_ref()
			.and_then(|artist| non_empty_trimmed_str(&artist.name))
			.or_else(|| {
				album.artists.as_ref().and_then(|artists| {
					artists
						.iter()
						.find_map(|artist| non_empty_trimmed_str(&artist.name))
				})
			})
			.map(str::to_string);
	}
	None
}

pub async fn set_rating(query: QsQuery<SetRatingQuery>) -> impl Responder {
	tracing::warn!(
		rating = query.rating,
		id = %query.id,
		"Ignoring setRating; Tidal does not support ratings"
	);
	SubsonicResponder(SubsonicResponseWrapper::ok())
}

pub async fn scrobble(
	query: QsQuery<ScrobbleQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let ParsedScrobbleParams {
		ids,
		times,
		submission,
	} = parse_scrobble_query(query.0);

	if ids.is_empty() {
		return SubsonicResponder(SubsonicResponseWrapper::ok());
	}

	let listenbrainz_token = match db.get_listenbrainz_details(&subsonic_ctx.user).await {
		Ok(Some(link)) if link.scrobble_enabled => {
			match crate::util::crypto::decrypt_string(&link.listenbrainz_token) {
				Ok(token) => Some(token),
				Err(error) => {
					tracing::warn!(
						user = %subsonic_ctx.user,
						error = %error,
						"Failed to decrypt ListenBrainz token"
					);
					None
				}
			}
		}
		Ok(Some(_)) => None,
		Ok(None) => None,
		Err(error) => {
			tracing::warn!(
				user = %subsonic_ctx.user,
				error = %error,
				"Failed to load ListenBrainz link"
			);
			None
		}
	};

	if !submission {
		if let Ok(tid) = ids[0].parse::<i64>()
			&& let Ok(track) = subsonic_ctx.tidal_api.get_track(tid).await
		{
			let played_at = times
				.first()
				.copied()
				.flatten()
				.and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
				.unwrap_or_else(chrono::Utc::now);
			let _ = db
				.record_scrobble(&subsonic_ctx.user, &ids[0], played_at, false)
				.await;

			if let Some(token) = listenbrainz_token {
				let artist_opt = if !track.title.trim().is_empty() {
					resolve_scrobble_artist(&subsonic_ctx.tidal_api, &track).await
				} else {
					None
				};
				if let (Some(artist), Some(title)) =
					(artist_opt, into_non_empty_trimmed(track.title))
				{
					let album_title = into_non_empty_trimmed(track.album.title);
					let duration = track.duration;
					let user = subsonic_ctx.into_inner().user;
					let span = tracing::Span::current();
					tokio::spawn(
						async move {
							if let Err(error) = LISTENBRAINZ_CLIENT
								.now_playing(
									&token,
									&title,
									&artist,
									album_title.as_deref(),
									Some(duration),
								)
								.await
							{
								tracing::warn!(
									user = %user,
									error = %error,
									"Failed to submit now playing to ListenBrainz"
								);
							}
						}
						.instrument(span),
					);
				} else {
					tracing::debug!(
						track_id = track.id,
						"Skipping ListenBrainz now_playing due to missing artist or title"
					);
				}
			}
		}
	} else {
		let max_items = ids.len().min(50);
		let mut scrobbles = if listenbrainz_token.is_some() {
			Vec::with_capacity(max_items)
		} else {
			Vec::new()
		};
		let mut event_batch = if subsonic_ctx.use_event_batch {
			Vec::with_capacity(max_items)
		} else {
			Vec::new()
		};
		let mut processed = 0usize;

		for (i, id_str) in ids.iter().enumerate() {
			if processed >= 50 || scrobbles.len() >= 50 {
				break;
			}
			if let Ok(tid) = id_str.parse::<i64>()
				&& let Ok(track) = subsonic_ctx.tidal_api.get_track(tid).await
			{
				let now = chrono::Utc::now();
				let timestamp = times
					.get(i)
					.copied()
					.flatten()
					.unwrap_or_else(|| now.timestamp() - (ids.len() - i) as i64 * 180);

				let played_at = chrono::DateTime::from_timestamp(timestamp, 0).unwrap_or(now);
				let _ = db
					.record_scrobble(&subsonic_ctx.user, id_str, played_at, true)
					.await;

				let track_id = track.id;
				let duration = track.duration;
				let artist_opt = if listenbrainz_token.is_some() && !track.title.trim().is_empty() {
					let resolved = resolve_scrobble_artist(&subsonic_ctx.tidal_api, &track).await;
					if resolved.is_none() {
						tracing::debug!(
							track_id,
							"Skipping ListenBrainz scrobble due to missing artist or title"
						);
					}
					resolved
				} else {
					if listenbrainz_token.is_some() {
						tracing::debug!(
							track_id,
							"Skipping ListenBrainz scrobble due to missing artist or title"
						);
					}
					None
				};

				if subsonic_ctx.use_event_batch && track_id > 0 {
					let duration_secs = duration.max(0);
					let end_ts_ms = (played_at.timestamp_millis() + duration_secs * 1000)
						.min(now.timestamp_millis());
					let quality = track
						.audio_quality
						.unwrap_or_else(|| "LOSSLESS".to_string());
					let audio_mode = track
						.audio_modes
						.and_then(|mut modes| {
							if modes.is_empty() {
								None
							} else {
								Some(modes.swap_remove(0))
							}
						})
						.unwrap_or_else(|| "STEREO".to_string());

					event_batch.push(PlaybackEvent {
						track_id,
						duration_secs,
						end_ts_ms,
						quality,
						audio_mode,
					});
				}

				if let Some(artist) = artist_opt
					&& let Some(title) = into_non_empty_trimmed(track.title)
				{
					scrobbles.push(ScrobbleTrack {
						track: title,
						artist,
						album: into_non_empty_trimmed(track.album.title),
						duration: Some(duration),
						timestamp,
					});
				}
				if listenbrainz_token.is_none() {
					processed += 1;
				}
			}
		}

		let SubsonicContext {
			user, tidal_api, ..
		} = subsonic_ctx.into_inner();

		if !event_batch.is_empty() {
			let span = tracing::Span::current();
			tokio::spawn(
				async move {
					let _ = tidal_api.send_event_batch(&event_batch).await;
				}
				.instrument(span),
			);
		}

		if !scrobbles.is_empty()
			&& let Some(token) = listenbrainz_token
		{
			let span = tracing::Span::current();
			tokio::spawn(
				async move {
					if let Err(error) = LISTENBRAINZ_CLIENT.scrobble(&token, &scrobbles).await {
						tracing::warn!(
							user = %user,
							error = %error,
							"Failed to submit scrobbles to ListenBrainz"
						);
					}
				}
				.instrument(span),
			);
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

pub async fn get_queue(
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	get_play_queue_impl(subsonic_ctx, db).await
}

#[derive(Deserialize)]
pub struct SavePlayQueueQuery {
	#[serde(default)]
	pub id: Vec<String>,
	pub current: Option<String>,
	pub position: Option<f64>,
}

pub async fn save_queue(
	query: QsQuery<SavePlayQueueQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	save_play_queue_impl(query, subsonic_ctx, db).await
}

pub async fn get_play_queue(
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	get_play_queue_impl(subsonic_ctx, db).await
}

pub async fn save_play_queue(
	query: QsQuery<SavePlayQueueQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	save_play_queue_impl(query, subsonic_ctx, db).await
}

async fn save_play_queue_impl(
	query: QsQuery<SavePlayQueueQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let q = query.0;
	let track_ids = q.id;
	let current_track_id = q.current;
	let position_ms = q.position.map(|p| p.round() as i64);
	let updated_at = chrono::Utc::now();

	let queue = DbPlayQueue {
		username: subsonic_ctx.into_inner().user,
		current_track_id,
		position_ms,
		track_ids,
		updated_at,
	};

	if let Err(e) = db.save_play_queue(&queue).await {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			0,
			format!("Failed to save play queue: {}", e),
		));
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

async fn get_play_queue_impl(
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let ctx = subsonic_ctx.into_inner();

	match db.get_play_queue(&ctx.user).await {
		Ok(Some(db_queue)) => {
			let changed = Cow::Owned(db_queue.updated_at.to_rfc3339());
			let songs = if !db_queue.track_ids.is_empty() {
				let api = &ctx.tidal_api;
				let ctx_ref = &ctx;
				let starred_lookup = ctx.starred_lookup();
				let starred_ref = &starred_lookup;
				crate::util::fetch_concurrently(db_queue.track_ids, 25, |id_str| async move {
					let tid = id_str.parse::<i64>().ok()?;
					let track = api.get_track(tid).await.ok()?;
					if !ctx_ref.visibility.allows_track(&track) {
						return None;
					}
					let starred = starred_ref.read();
					Some(map_tidal_track_into_subsonic_with_starred(
						track, &starred, None, None,
					))
				})
				.await
			} else {
				Vec::new()
			};

			let current = db_queue
				.current_track_id
				.filter(|current| songs.iter().any(|song| song.id == *current));
			let position = current.as_ref().and(db_queue.position_ms);
			let entry = if songs.is_empty() { None } else { Some(songs) };
			let play_queue = PlayQueue {
				current,
				position,
				username: ctx.user,
				changed,
				changed_schema: db_queue.updated_at.timestamp_millis(),
				entry,
			};

			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.play_queue = Some(play_queue);
			SubsonicResponder(resp)
		}
		Ok(None) => {
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.play_queue = Some(PlayQueue {
				current: None,
				position: None,
				username: ctx.user,
				changed: Cow::Borrowed(UNIX_EPOCH_RFC3339),
				changed_schema: 0,
				entry: Some(Vec::new()),
			});
			SubsonicResponder(resp)
		}
		Err(e) => SubsonicResponder(SubsonicResponseWrapper::error(
			0,
			format!("Failed to retrieve play queue: {}", e),
		)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::models::entities::{Album, Artist, Track};

	#[test]
	fn test_resolve_track_artist_name_fallbacks() {
		let mut track = Track::default();
		track.artist.name = "Primary Artist".to_string();
		track.artists.push(Artist {
			name: "Secondary Artist".to_string(),
			..Default::default()
		});
		assert_eq!(resolve_track_artist_name(&track), Some("Primary Artist"));

		track.artist.name = "   ".to_string();
		assert_eq!(resolve_track_artist_name(&track), Some("Secondary Artist"));

		track.artists.clear();
		track.album = Album {
			artist: Some(Artist {
				name: "Album Artist".to_string(),
				..Default::default()
			}),
			..Default::default()
		};
		assert_eq!(resolve_track_artist_name(&track), Some("Album Artist"));

		track.album.artist = Some(Artist {
			name: "".to_string(),
			..Default::default()
		});
		track.album.artists = Some(vec![Artist {
			name: "Album Artists Entry".to_string(),
			..Default::default()
		}]);
		assert_eq!(
			resolve_track_artist_name(&track),
			Some("Album Artists Entry")
		);

		track.album.artists = None;
		assert_eq!(resolve_track_artist_name(&track), None);
	}

	#[test]
	fn test_normalize_scrobble_timestamp_handles_ms_and_secs() {
		assert_eq!(
			normalize_scrobble_timestamp(1_765_387_200_000),
			1_765_387_200
		);
		assert_eq!(normalize_scrobble_timestamp(1_765_387_200), 1_765_387_200);
	}

	#[test]
	fn test_scrobble_query_preserves_multiple_ids_and_times_in_order() {
		let qs = "u=alice&t=deadbeef&s=salt&v=1.16.1&c=app\
			&id=101&id=202&id=303\
			&time=1765387200000&time=1765387380000&time=1765387560\
			&submission=true";
		let query: ScrobbleQuery = serde_qs::from_str(qs).unwrap();
		let parsed = parse_scrobble_query(query);
		assert_eq!(parsed.ids, vec!["101", "202", "303"]);
		assert_eq!(
			parsed.times,
			vec![
				Some(1_765_387_200),
				Some(1_765_387_380),
				Some(1_765_387_560)
			]
		);
		assert!(parsed.submission);

		// Interleaved id/time pairs preserve exact order
		let interleaved = "id=10&time=1000&id=20&time=2000&id=30&time=3000";
		let parsed = parse_scrobble_query(serde_qs::from_str(interleaved).unwrap());
		assert_eq!(parsed.ids, vec!["10", "20", "30"]);
		assert_eq!(parsed.times, vec![Some(1000), Some(2000), Some(3000)]);
		assert!(parsed.submission);

		// Single now-playing submission=false
		let now_playing = "id=999&time=1765387200000&submission=false";
		let parsed = parse_scrobble_query(serde_qs::from_str(now_playing).unwrap());
		assert_eq!(parsed.ids, vec!["999"]);
		assert_eq!(parsed.times, vec![Some(1_765_387_200)]);
		assert!(!parsed.submission);

		// Missing ids yields empty list
		let empty = "u=alice&v=1.16.1";
		let parsed = parse_scrobble_query(serde_qs::from_str(empty).unwrap());
		assert!(parsed.ids.is_empty());
		assert!(parsed.times.is_empty());
		assert!(parsed.submission);
	}

	#[test]
	fn test_save_play_queue_query_single_and_multiple_ids() {
		let single: SavePlayQueueQuery =
			serde_qs::from_str("id=111&current=111&position=4200").unwrap();
		assert_eq!(single.id, vec!["111"]);
		assert_eq!(single.current.as_deref(), Some("111"));
		assert_eq!(single.position, Some(4200.0));

		let multi: SavePlayQueueQuery =
			serde_qs::from_str("id=111&id=222&id=333&current=222").unwrap();
		assert_eq!(multi.id, vec!["111", "222", "333"]);
		assert_eq!(multi.current.as_deref(), Some("222"));

		let empty: SavePlayQueueQuery = serde_qs::from_str("u=alice").unwrap();
		assert!(empty.id.is_empty());
	}
}
