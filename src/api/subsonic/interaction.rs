use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use super::now_playing;
use crate::api::listenbrainz::{LISTENBRAINZ_CLIENT, ScrobbleTrack};
use crate::api::subsonic::mapping::map_tidal_track_ref_with_starred;
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{PlayQueue, Song, SubsonicResponseWrapper};
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::library::{ItemKind, Play};
use crate::db::{DbManager, PlayQueue as DbPlayQueue};
use crate::tidal::error::TidalError;
use crate::tidal::event_batch::PlaybackEvent;
use crate::tidal::models::entities::Track;
use crate::util::http_client::QsQuery;
use actix_web::{Responder, web};
use futures_util::StreamExt;
use serde::Deserialize;
use tracing::Instrument;

const UNIX_EPOCH_RFC3339: &str = "1970-01-01T00:00:00+00:00";

#[derive(Deserialize)]
pub struct SetRatingQuery {
	id: Option<String>,
	rating: Option<String>,
	#[serde(rename = "mediaType", alias = "type")]
	media_type: Option<String>,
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
	#[serde(default, rename = "c")]
	pub client: String,
	pub position: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedScrobbleParams {
	ids: Vec<String>,
	times: Vec<Option<i64>>,
	submission: bool,
	client: String,
	position: u64,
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
		client: query.client,
		position: query.position.unwrap_or_default(),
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

pub(super) fn resolve_track_artist_name(
	track: &crate::tidal::models::entities::Track,
) -> Option<&str> {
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
		&& let Ok(album) = api.get_album_arc(track.album.id).await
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

async fn rating_kind(
	ctx: &SubsonicContext,
	id: i64,
	hint: Option<ItemKind>,
) -> Result<Option<ItemKind>, TidalError> {
	let api = &ctx.tidal_api;
	for kind in [ItemKind::Song, ItemKind::Album, ItemKind::Artist] {
		if hint.is_some_and(|hint| hint != kind) {
			continue;
		}
		let allowed = match kind {
			ItemKind::Song => api
				.get_track_arc(id)
				.await
				.map(|track| ctx.visibility.allows_track(&track)),
			ItemKind::Album => api
				.get_album_arc(id)
				.await
				.map(|album| ctx.visibility.allows_album(&album)),
			ItemKind::Artist => api
				.get_artist_arc(id)
				.await
				.map(|artist| ctx.visibility.allows_artist(&artist)),
		};
		match allowed {
			Ok(visible) => return Ok(visible.then_some(kind)),
			Err(TidalError::ResourceNotFound(..)) => continue,
			Err(error) => return Err(error),
		}
	}
	Ok(None)
}

pub async fn set_rating(
	query: QsQuery<SetRatingQuery>,
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let Some(id) = query
		.id
		.as_deref()
		.and_then(|s| s.parse::<i64>().ok())
		.filter(|id| *id > 0)
	else {
		return SubsonicResponder(SubsonicResponseWrapper::error(10, "Invalid id"));
	};
	let Some(rating @ 0..=5) = query.rating.as_deref().and_then(|s| s.parse::<i16>().ok()) else {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Rating must be between 0 and 5",
		));
	};
	let hint = match query.media_type.as_deref() {
		None => None,
		Some("song" | "track" | "music") => Some(ItemKind::Song),
		Some("album") => Some(ItemKind::Album),
		Some("artist") => Some(ItemKind::Artist),
		Some(_) => {
			return SubsonicResponder(SubsonicResponseWrapper::error(10, "Invalid mediaType"));
		}
	};
	let kind = match rating_kind(&ctx, id, hint).await {
		Ok(Some(kind)) => kind,
		Ok(None) => return SubsonicResponder(SubsonicResponseWrapper::error(70, "Item not found")),
		Err(error) => {
			return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&error));
		}
	};
	match db.set_rating(&ctx.user, kind, id, rating).await {
		Ok(()) => SubsonicResponder(SubsonicResponseWrapper::ok()),
		Err(error) => database_error(error),
	}
}
pub async fn scrobble(
	query: QsQuery<ScrobbleQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> impl Responder {
	process_scrobbles(parse_scrobble_query(query.0), subsonic_ctx, db, None).await
}

pub(super) async fn submit_playback(
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
	track: Arc<Track>,
) -> SubsonicResponder {
	let params = ParsedScrobbleParams {
		ids: vec![track.id.to_string()],
		times: vec![Some(chrono::Utc::now().timestamp())],
		submission: true,
		client: String::new(),
		position: 0,
	};
	process_scrobbles(params, ctx, db, Some(track)).await
}

async fn process_scrobbles(
	params: ParsedScrobbleParams,
	subsonic_ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
	mut reported_track: Option<Arc<Track>>,
) -> SubsonicResponder {
	let from_report = reported_track.is_some();
	let ParsedScrobbleParams {
		ids,
		times,
		submission,
		client,
		position,
	} = params;
	let received = Instant::now();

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
		if let Some(track) = visible_track(&subsonic_ctx, &ids[0]).await {
			now_playing::start(&subsonic_ctx, &track, client, position, received);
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
				if let (Some(artist), Some(title)) = (
					artist_opt,
					non_empty_trimmed_str(&track.title).map(str::to_owned),
				) {
					let album_title = non_empty_trimmed_str(&track.album.title).map(str::to_owned);
					let duration = track.duration;
					let user = subsonic_ctx.user.clone();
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
		let mut db_entries = Vec::with_capacity(max_items);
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

		for (i, id_str) in ids.iter().take(max_items).enumerate() {
			let track = match reported_track.take() {
				Some(track) => Some(track),
				None => visible_track(&subsonic_ctx, id_str).await,
			};
			if let Some(track) = track {
				let now = chrono::Utc::now();
				let timestamp = times
					.get(i)
					.copied()
					.flatten()
					.unwrap_or_else(|| now.timestamp() - (max_items - i - 1) as i64 * 180);

				let played_at = chrono::DateTime::from_timestamp(timestamp, 0).unwrap_or(now);
				db_entries.push(Play {
					track_id: id_str,
					album_id: track.album.id,
					artist_id: track.artist.id,
					played_at,
				});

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
						.as_deref()
						.unwrap_or("LOSSLESS")
						.to_owned();
					let audio_mode = track
						.audio_modes
						.as_deref()
						.and_then(|modes| modes.first())
						.map(String::as_str)
						.unwrap_or("STEREO")
						.to_owned();

					event_batch.push(PlaybackEvent {
						track_id,
						duration_secs,
						end_ts_ms,
						quality,
						audio_mode,
					});
				}

				if let Some(artist) = artist_opt
					&& let Some(title) = non_empty_trimmed_str(&track.title)
				{
					scrobbles.push(ScrobbleTrack {
						track: title.to_owned(),
						artist,
						album: non_empty_trimmed_str(&track.album.title).map(str::to_owned),
						duration: Some(duration),
						timestamp,
					});
				}
			}
		}

		if !db_entries.is_empty() {
			if let Err(error) = db
				.record_scrobbles_batch(&subsonic_ctx.user, &db_entries)
				.await
			{
				return database_error(error);
			}
			if !from_report {
				now_playing::finish(&subsonic_ctx, &client, &db_entries, received);
			}
		}

		if !event_batch.is_empty() {
			let tidal_api = subsonic_ctx.tidal_api.clone();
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
			let user = subsonic_ctx.user.clone();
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

pub(super) async fn visible_track(ctx: &SubsonicContext, id: &str) -> Option<Arc<Track>> {
	let id = id.parse::<i64>().ok()?;
	if id <= 0 || !ctx.visibility.allows_track_id(id) {
		return None;
	}
	let track = ctx.tidal_api.get_track_arc(id).await.ok()?;
	ctx.visibility.allows_track(&track).then_some(track)
}

pub(super) fn database_error(error: sqlx::Error) -> SubsonicResponder {
	tracing::error!(%error, "Failed to access Subsonic playback data");
	SubsonicResponder(SubsonicResponseWrapper::error(
		0,
		"Failed to access playback data",
	))
}

#[derive(Deserialize)]
pub struct SavePlayQueueQuery {
	#[serde(default)]
	pub id: Vec<String>,
	pub current: Option<String>,
	#[serde(rename = "currentIndex")]
	pub current_index: Option<String>,
	pub position: Option<f64>,
	#[serde(default, rename = "c")]
	pub client: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueMode {
	Id,
	Index,
}

impl SavePlayQueueQuery {
	fn selected_index(&self, mode: QueueMode) -> Result<Option<i32>, &'static str> {
		if mode == QueueMode::Id {
			return Ok(self
				.current
				.as_ref()
				.and_then(|current| self.id.iter().position(|id| id == current))
				.and_then(|index| i32::try_from(index).ok()));
		}
		if self.id.is_empty() && self.current_index.is_none() {
			return Ok(None);
		}
		if self
			.id
			.iter()
			.any(|id| !id.parse::<i64>().is_ok_and(|n| n > 0))
		{
			return Err("Invalid song ID");
		}
		self.current_index
			.as_deref()
			.and_then(|raw| raw.parse::<i32>().ok())
			.filter(|&index| index >= 0 && (index as usize) < self.id.len())
			.map(Some)
			.ok_or("Missing or invalid currentIndex")
	}
}

pub async fn save_play_queue(
	query: QsQuery<SavePlayQueueQuery>,
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	save_play_queue_impl(&query, &ctx, &db, QueueMode::Id).await
}

pub async fn save_play_queue_by_index(
	query: QsQuery<SavePlayQueueQuery>,
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	save_play_queue_impl(&query, &ctx, &db, QueueMode::Index).await
}

async fn save_play_queue_impl(
	q: &SavePlayQueueQuery,
	ctx: &SubsonicContext,
	db: &DbManager,
	mode: QueueMode,
) -> SubsonicResponder {
	let current_index = match q.selected_index(mode) {
		Ok(index) => index,
		Err(message) => return SubsonicResponder(SubsonicResponseWrapper::error(10, message)),
	};
	let position = q.position.unwrap_or_default();
	if !position.is_finite() || position < 0.0 || position >= i64::MAX as f64 {
		return SubsonicResponder(SubsonicResponseWrapper::error(10, "Invalid position"));
	}
	let position_ms = current_index.map(|_| position.round() as i64);
	match db
		.save_play_queue(&ctx.user, &q.id, current_index, position_ms, &q.client)
		.await
	{
		Ok(()) => SubsonicResponder(SubsonicResponseWrapper::ok()),
		Err(error) => database_error(error),
	}
}

pub async fn get_play_queue(
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	get_play_queue_impl(&ctx, &db, QueueMode::Id).await
}

pub async fn get_play_queue_by_index(
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	get_play_queue_impl(&ctx, &db, QueueMode::Index).await
}

pub(super) async fn ordered_songs(
	ctx: &SubsonicContext,
	track_ids: &[String],
	selected: Option<usize>,
) -> (Vec<Song>, Option<usize>) {
	let mut tracks: HashMap<_, _> = track_ids.iter().map(|id| (id.as_str(), None)).collect();
	futures_util::stream::iter(&mut tracks)
		.for_each_concurrent(25, |(&id, slot)| async move {
			*slot = visible_track(ctx, id).await;
		})
		.await;

	let mut visible_index = None;
	let mut songs = Vec::with_capacity(track_ids.len());
	let starred = ctx.starred_lookup();
	let starred = starred.read();
	for (original_index, id) in track_ids.iter().enumerate() {
		let Some(Some(track)) = tracks.get(id.as_str()) else {
			continue;
		};
		if Some(original_index) == selected {
			visible_index = Some(songs.len());
		}
		songs.push(map_tidal_track_ref_with_starred(
			track, &starred, None, None,
		));
	}
	(songs, visible_index)
}

async fn read_queue(ctx: &SubsonicContext, queue: DbPlayQueue, mode: QueueMode) -> PlayQueue {
	let selected = queue
		.current_index
		.and_then(|index| usize::try_from(index).ok())
		.filter(|&index| queue.track_ids.get(index) == queue.current_track_id.as_ref())
		.or_else(|| {
			queue
				.current_track_id
				.as_ref()
				.and_then(|id| queue.track_ids.iter().position(|track_id| track_id == id))
		});

	let (songs, visible_index) = ordered_songs(ctx, &queue.track_ids, selected).await;
	PlayQueue {
		current: queue
			.current_track_id
			.filter(|_| mode == QueueMode::Id && visible_index.is_some()),
		current_index: visible_index.filter(|_| mode == QueueMode::Index),
		position: visible_index.map(|_| queue.position_ms.unwrap_or_default()),
		username: queue.username,
		changed: Cow::Owned(queue.updated_at.to_rfc3339()),
		changed_by: queue.changed_by,
		changed_schema: (mode == QueueMode::Id).then(|| queue.updated_at.timestamp_millis()),
		entry: Some(songs),
	}
}

async fn get_play_queue_impl(
	ctx: &SubsonicContext,
	db: &DbManager,
	mode: QueueMode,
) -> SubsonicResponder {
	let queue = match db.get_play_queue(&ctx.user).await {
		Ok(Some(queue)) => read_queue(ctx, queue, mode).await,
		Ok(None) => PlayQueue {
			current: None,
			current_index: None,
			position: None,
			username: ctx.user.clone(),
			changed: Cow::Borrowed(UNIX_EPOCH_RFC3339),
			changed_by: String::new(),
			changed_schema: (mode == QueueMode::Id).then_some(0),
			entry: Some(Vec::new()),
		},
		Err(error) => return database_error(error),
	};
	let mut resp = SubsonicResponseWrapper::ok();
	match mode {
		QueueMode::Id => resp.response.play_queue = Some(queue),
		QueueMode::Index => resp.response.play_queue_by_index = Some(queue),
	}
	resp.enrich(ctx).await;
	SubsonicResponder(resp)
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

		let interleaved = "id=10&time=1000&id=20&time=2000&id=30&time=3000";
		let parsed = parse_scrobble_query(serde_qs::from_str(interleaved).unwrap());
		assert_eq!(parsed.ids, vec!["10", "20", "30"]);
		assert_eq!(parsed.times, vec![Some(1000), Some(2000), Some(3000)]);
		assert!(parsed.submission);

		let now_playing = "id=999&time=1765387200000&submission=false";
		let parsed = parse_scrobble_query(serde_qs::from_str(now_playing).unwrap());
		assert_eq!(parsed.ids, vec!["999"]);
		assert_eq!(parsed.times, vec![Some(1_765_387_200)]);
		assert!(!parsed.submission);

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
