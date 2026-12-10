use crate::api::lastfm::{LASTFM_CLIENT, ScrobbleTrack};
use crate::api::subsonic::models::{PlayQueue, SubsonicResponseWrapper};
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::{DbManager, PlayQueue as DbPlayQueue};
use crate::tidal::event_batch::PlaybackEvent;
use actix_web::{Responder, web};
use serde::Deserialize;
use serde_qs::actix::QsQuery;
use std::collections::HashMap;
use tracing::Instrument;

#[derive(Deserialize)]
pub struct SetRatingQuery {
	pub id: String,
	pub rating: i32,
}

pub async fn set_rating(query: web::Query<SetRatingQuery>) -> impl Responder {
	tracing::warn!(
		"Ignoring setRating (rating: {}) for id: {}. Tidal does not support ratings.",
		query.rating,
		query.id
	);
	SubsonicResponder(SubsonicResponseWrapper::ok())
}

pub async fn scrobble(
	req: actix_web::HttpRequest,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let mut ids = Vec::new();
	let mut times = Vec::new();
	let mut submission = true;

	let q = req.query_string();
	let parsed: HashMap<String, String> = serde_qs::from_str(q).unwrap_or_default();
	for (k, v) in parsed {
		if k == "id" {
			ids.push(v);
		} else if k == "time" {
			if let Ok(t) = v.parse::<i64>() {
				times.push(t);
			}
		} else if k == "submission" && v == "false" {
			submission = false;
		}
	}

	if ids.is_empty() {
		return SubsonicResponder(SubsonicResponseWrapper::ok());
	}

	let api = &subsonic_ctx.tidal_api;
	let lastfm_session_key = if LASTFM_CLIENT.is_configured() {
		db.get_lastfm_details(&subsonic_ctx.user)
			.await
			.ok()
			.flatten()
			.map(|details| details.0)
	} else {
		None
	};

	if !submission {
		if let Ok(tid) = ids[0].parse::<i64>()
			&& let Ok(track) = api.get_track(tid).await
		{
			let played_at = times
				.first()
				.copied()
				.and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
				.unwrap_or(chrono::Utc::now());
			let _ = db
				.record_scrobble(&subsonic_ctx.user, &ids[0], played_at, false)
				.await;

			if let Some(session_key) = &lastfm_session_key {
				let _ = LASTFM_CLIENT
					.now_playing(
						session_key,
						&track.title,
						&track.artist.name,
						Some(&track.album.title),
						Some(track.duration),
					)
					.await;
			}
		}
	} else {
		let mut scrobbles = Vec::with_capacity(ids.len().min(50));
		let mut event_batch = Vec::new();
		for (i, id_str) in ids.iter().enumerate() {
			if scrobbles.len() >= 50 {
				break;
			}
			if let Ok(tid) = id_str.parse::<i64>()
				&& let Ok(track) = api.get_track(tid).await
			{
				let timestamp = times.get(i).copied().unwrap_or_else(|| {
					let now = chrono::Utc::now().timestamp();
					now - (ids.len() - i) as i64 * 180
				});

				let played_at =
					chrono::DateTime::from_timestamp(timestamp, 0).unwrap_or(chrono::Utc::now());
				let _ = db
					.record_scrobble(&subsonic_ctx.user, id_str, played_at, true)
					.await;

				if subsonic_ctx.use_event_batch && track.id > 0 {
					let duration_secs = track.duration.max(0);
					let end_ts_ms = (played_at.timestamp_millis() + duration_secs * 1000)
						.min(chrono::Utc::now().timestamp_millis());
					let quality = track
						.audio_quality
						.clone()
						.unwrap_or_else(|| "LOSSLESS".to_string());
					let audio_mode = track
						.audio_modes
						.as_ref()
						.and_then(|modes| modes.first().cloned())
						.unwrap_or_else(|| "STEREO".to_string());

					event_batch.push(PlaybackEvent {
						track_id: track.id,
						duration_secs,
						end_ts_ms,
						quality,
						audio_mode,
					});
				}

				scrobbles.push(ScrobbleTrack {
					track: track.title,
					artist: track.artist.name,
					album: Some(track.album.title),
					duration: Some(track.duration),
					timestamp,
				});
			}
		}

		if !event_batch.is_empty() {
			let api = api.clone();
			let span = tracing::Span::current();
			tokio::spawn(
				async move {
					let _ = api.send_event_batch(&event_batch).await;
				}
				.instrument(span),
			);
		}

		if !scrobbles.is_empty()
			&& let Some(session_key) = &lastfm_session_key
		{
			let _ = LASTFM_CLIENT.scrobble(session_key, &scrobbles).await;
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

pub async fn get_queue(
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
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
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	save_play_queue_impl(query, subsonic_ctx, db).await
}

pub async fn get_play_queue(
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	get_play_queue_impl(subsonic_ctx, db).await
}

pub async fn save_play_queue(
	query: QsQuery<SavePlayQueueQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	save_play_queue_impl(query, subsonic_ctx, db).await
}

async fn save_play_queue_impl(
	query: QsQuery<SavePlayQueueQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let q = query.into_inner();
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
			&format!("Failed to save play queue: {}", e),
		));
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

async fn get_play_queue_impl(
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let mut resp = SubsonicResponseWrapper::ok();
	let ctx = subsonic_ctx.into_inner();

	match db.get_play_queue(&ctx.user).await {
		Ok(Some(db_queue)) => {
			let changed = "2026-01-01T00:00:00.000Z".to_string();
			let mut songs = Vec::new();

			if !db_queue.track_ids.is_empty() {
				let api = &ctx.tidal_api;
				for id_str in db_queue.track_ids.iter() {
					if let Ok(tid) = id_str.parse::<i64>()
						&& let Ok(track) = api.get_track(tid).await
						&& ctx.visibility.allows_track(&track)
					{
						songs.push(crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
							&track,
							Some(&ctx),
							None,
							None,
						));
					}
				}
			}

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

			resp.response.play_queue = Some(play_queue);
			SubsonicResponder(resp)
		}
		Ok(None) => {
			let changed = "2026-01-01T00:00:00.000Z".to_string();
			resp.response.play_queue = Some(PlayQueue {
				current: None,
				position: None,
				username: ctx.user,
				changed,
				changed_schema: 0,
				entry: Some(Vec::new()),
			});
			SubsonicResponder(resp)
		}
		Err(e) => SubsonicResponder(SubsonicResponseWrapper::error(
			0,
			&format!("Failed to retrieve play queue: {}", e),
		)),
	}
}
