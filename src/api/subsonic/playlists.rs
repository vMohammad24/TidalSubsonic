use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use actix_web::web;
use futures_util::{StreamExt, stream};
use moka::sync::Cache;
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};
use uuid::Uuid;

use crate::api::subsonic::interaction::ordered_songs;
use crate::api::subsonic::mapping::{
	map_local_playlist_into_subsonic, map_tidal_playlist_into_subsonic, map_tidal_tracks_ref_batch,
};
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{
	Playlist as SubsonicPlaylist, Playlists, Song, SubsonicResponseWrapper,
};
use crate::api::subsonic::response::SubsonicResponder;
use crate::db::{DbManager, LocalPlaylistError, LocalPlaylistTracks, LocalPlaylistWithCount};
use crate::tidal::api::{TRACK_CACHE, cache_ttl, catalog::BATCH_SIZE};
use crate::tidal::error::TidalError;
use crate::tidal::models::entities::{MixGains, MixPlaylistInfo, Playlist as TidalPlaylist, Track};
use crate::util::http_client::QsQuery;

const EPOCH_CREATED_UTC: &str = "1970-01-01T00:00:00Z";

static TRACK_LENGTHS: LazyLock<Cache<i64, i64>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(32_768)
		.time_to_live(cache_ttl())
		.build()
});

fn validate_optional_playlist_name(raw: Option<&str>) -> Result<Option<&str>, &'static str> {
	match raw {
		Some(value) => {
			let trimmed = value.trim();
			if trimmed.is_empty() {
				Err("Parameter 'name' cannot be empty")
			} else {
				Ok(Some(trimmed))
			}
		}
		None => Ok(None),
	}
}

fn deserialize_song_ids<'de, D: Deserializer<'de>>(
	deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
	let ids = crate::util::http_client::deserialize_list(deserializer)?;
	if ids.as_deref().is_some_and(|ids| {
		ids.iter().any(|id| {
			id.len() > 18 || id.starts_with('0') || !id.as_bytes().iter().all(u8::is_ascii_digit)
		})
	}) {
		return Err(de::Error::custom("Invalid song ID"));
	}
	Ok(ids)
}

fn validate_tidal_metadata(
	name: Option<&str>,
	description: Option<&str>,
) -> Result<(), &'static str> {
	if name.is_some_and(|name| name.chars().nth(250).is_some()) {
		return Err("Playlist name exceeds 250 characters");
	}
	if description.is_some_and(|desc| desc.chars().nth(500).is_some()) {
		return Err("Playlist description exceeds 500 characters");
	}
	Ok(())
}

fn deserialize_u32_list<'de, D>(deserializer: D) -> Result<Option<Vec<u32>>, D::Error>
where
	D: Deserializer<'de>,
{
	struct U32ListVisitor;

	impl<'de> Visitor<'de> for U32ListVisitor {
		type Value = Option<Vec<u32>>;

		fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
			formatter.write_str("a non-negative integer, string, or sequence of integers")
		}

		fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
		where
			E: de::Error,
		{
			let idx = u32::try_from(v).map_err(|_| E::custom("song index out of range"))?;
			Ok(Some(vec![idx]))
		}

		fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
		where
			E: de::Error,
		{
			let idx = u32::try_from(v).map_err(|_| E::custom("song index must be non-negative"))?;
			Ok(Some(vec![idx]))
		}

		fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
		where
			E: de::Error,
		{
			let mut res = Vec::new();
			for part in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
				let idx = part
					.parse::<u32>()
					.map_err(|_| E::custom(format!("invalid song index: {part}")))?;
				res.push(idx);
			}
			Ok(if res.is_empty() { None } else { Some(res) })
		}

		fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
		where
			A: de::SeqAccess<'de>,
		{
			let mut res = Vec::with_capacity(seq.size_hint().unwrap_or(0));
			while let Some(value) = seq.next_element::<Cow<'de, str>>()? {
				for part in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
					let idx = part
						.parse::<u32>()
						.map_err(|_| de::Error::custom(format!("invalid song index: {part}")))?;
					res.push(idx);
				}
			}
			Ok(if res.is_empty() { None } else { Some(res) })
		}

		fn visit_none<E>(self) -> Result<Self::Value, E>
		where
			E: de::Error,
		{
			Ok(None)
		}

		fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
		where
			D2: Deserializer<'de>,
		{
			deserializer.deserialize_any(self)
		}
	}

	deserializer.deserialize_any(U32ListVisitor)
}

fn map_tidal_playlist_error(err: &TidalError) -> SubsonicResponseWrapper {
	match err {
		TidalError::ApiError(400 | 422, _) => {
			SubsonicResponseWrapper::error(10, "Invalid playlist parameters")
		}
		TidalError::ResourceNotFound(_, _) | TidalError::ApiError(404, _) => {
			SubsonicResponseWrapper::error(70, "Playlist not found")
		}
		_ => SubsonicResponseWrapper::from_upstream_error(err),
	}
}

async fn validate_local_tracks(
	ctx: &SubsonicContext,
	ids: &[String],
) -> Result<(), (i32, &'static str)> {
	ctx.tidal_api
		.ensure_playlist_tracks(ids.iter().filter_map(|id| id.parse().ok()))
		.await
		.map_err(|error| match error {
			TidalError::ResourceNotFound(..) | TidalError::ApiError(400 | 404 | 422, _) => {
				(10, "Invalid song ID")
			}
			_ => crate::api::error::upstream_response(&error),
		})
}

fn local_edit_error(id: Uuid, error: LocalPlaylistError) -> SubsonicResponder {
	SubsonicResponder(match error {
		LocalPlaylistError::InvalidIndex => {
			SubsonicResponseWrapper::error(10, "Invalid song index")
		}
		LocalPlaylistError::NotFound => SubsonicResponseWrapper::error(70, "Playlist not found"),
		LocalPlaylistError::Database(error) => {
			tracing::error!(playlist_id = %id, %error, "Failed to update local playlist");
			SubsonicResponseWrapper::error(0, "Failed to update local playlist")
		}
	})
}

#[derive(Deserialize)]
pub struct CreatePlaylistQuery {
	#[serde(rename = "playlistId")]
	pub playlist_id: Option<String>,
	pub name: Option<String>,
	pub description: Option<String>,
	pub comment: Option<String>,
	#[serde(rename = "songId", default, deserialize_with = "deserialize_song_ids")]
	pub song_ids: Option<Vec<String>>,
}

pub async fn create_playlist(
	query: QsQuery<CreatePlaylistQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let api = &subsonic_ctx.tidal_api;
	let desc = query.description.as_deref().or(query.comment.as_deref());
	if !subsonic_ctx.use_playlists
		&& let Err(msg) = validate_tidal_metadata(query.name.as_deref().map(str::trim), desc)
	{
		return SubsonicResponder(SubsonicResponseWrapper::error(10, msg));
	}
	let existing_playlist_id = query
		.playlist_id
		.as_deref()
		.map(str::trim)
		.filter(|id| !id.is_empty());

	if let Some(playlist_id) = existing_playlist_id {
		let updated_name = match validate_optional_playlist_name(query.name.as_deref()) {
			Ok(name) => name,
			Err(msg) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(10, msg));
			}
		};

		if subsonic_ctx.use_playlists {
			let id = match Uuid::parse_str(playlist_id) {
				Ok(uuid) => uuid,
				Err(_) => {
					return SubsonicResponder(SubsonicResponseWrapper::error(
						10,
						"Invalid playlist ID format",
					));
				}
			};

			if let Some(ids) = &query.song_ids
				&& let Err((code, msg)) = validate_local_tracks(&subsonic_ctx, ids).await
			{
				return SubsonicResponder(SubsonicResponseWrapper::error(code, msg));
			}
			let tracks = match query.song_ids.as_deref() {
				Some(ids) => LocalPlaylistTracks::Replace(ids),
				None if updated_name.is_none() && desc.is_none() => {
					LocalPlaylistTracks::Replace(&[])
				}
				None => LocalPlaylistTracks::Keep,
			};
			if let Err(error) = db
				.update_local_playlist(id, &subsonic_ctx.user, updated_name, desc, tracks)
				.await
			{
				return local_edit_error(id, error);
			}
			return SubsonicResponder(local_playlist(id, &subsonic_ctx, &db).await);
		}

		let existing_playlist = match api.get_playlist(playlist_id).await {
			Ok(playlist) => playlist,
			Err(e) => {
				tracing::warn!(
					playlist_id = %playlist_id,
					error = %e,
					"Failed to fetch Tidal playlist for update"
				);
				return SubsonicResponder(map_tidal_playlist_error(&e));
			}
		};

		let replace_tracks = query.song_ids.is_some() || (updated_name.is_none() && desc.is_none());
		if replace_tracks
			&& let Err(e) = api
				.replace_playlist_tracks(playlist_id, query.song_ids.as_deref().unwrap_or_default())
				.await
		{
			tracing::error!(
				playlist_id = %playlist_id,
				error = %e,
				"Failed to replace Tidal playlist tracks"
			);
			return SubsonicResponder(map_tidal_playlist_error(&e));
		}

		if (updated_name.is_some() || desc.is_some())
			&& let Err(e) = api.update_playlist(playlist_id, updated_name, desc).await
		{
			tracing::error!(
				playlist_id = %playlist_id,
				error = %e,
				"Failed to update Tidal playlist metadata"
			);
			return SubsonicResponder(map_tidal_playlist_error(&e));
		}

		let updated_playlist = match api.get_playlist(playlist_id).await {
			Ok(playlist) => playlist,
			Err(_) => {
				let mut playlist = existing_playlist;
				if let Some(name) = updated_name {
					name.clone_into(&mut playlist.title);
				}
				if let Some(description) = desc {
					playlist.description = Some(description.to_owned());
				}
				playlist
			}
		};
		let submitted = replace_tracks.then(|| query.song_ids.as_deref().unwrap_or_default());
		return SubsonicResponder(tidal_playlist(updated_playlist, submitted, &subsonic_ctx).await);
	}

	let Some(name) = query
		.name
		.as_deref()
		.map(str::trim)
		.filter(|name| !name.is_empty())
	else {
		return SubsonicResponder(SubsonicResponseWrapper::error(
			10,
			"Required parameter 'name' is missing",
		));
	};

	if subsonic_ctx.use_playlists {
		let ids = query.song_ids.as_deref().unwrap_or_default();
		if let Err((code, msg)) = validate_local_tracks(&subsonic_ctx, ids).await {
			return SubsonicResponder(SubsonicResponseWrapper::error(code, msg));
		}
		let resp = match db
			.create_local_playlist(&subsonic_ctx.user, name, desc, ids)
			.await
		{
			Ok(playlist) => {
				let (songs, _) = ordered_songs(&subsonic_ctx, ids, None).await;
				with_entries(
					map_local_playlist_into_subsonic(playlist, &subsonic_ctx.visibility),
					songs,
					&subsonic_ctx,
				)
				.await
			}
			Err(e) => {
				tracing::error!(
					user = %subsonic_ctx.user,
					error = %e,
					"Failed to create local playlist"
				);
				SubsonicResponseWrapper::error(0, "Failed to create local playlist")
			}
		};
		return SubsonicResponder(resp);
	}

	let resp = match api.create_playlist(name, desc).await {
		Ok(playlist) => {
			let mut returned_playlist = playlist;
			if let Some(ids) = &query.song_ids
				&& !ids.is_empty()
			{
				if let Err(e) = api
					.add_tracks_to_playlist(&returned_playlist.uuid, ids)
					.await
				{
					tracing::error!(
						playlist_id = %returned_playlist.uuid,
						error = %e,
						"Failed to add initial tracks to Tidal playlist"
					);
					if let Err(error) = api.delete_playlist(&returned_playlist.uuid).await {
						tracing::error!(playlist_id = %returned_playlist.uuid, %error, "Failed to roll back playlist creation");
					}
					return SubsonicResponder(map_tidal_playlist_error(&e));
				}
				returned_playlist = api
					.get_playlist(&returned_playlist.uuid)
					.await
					.unwrap_or(returned_playlist);
			}
			let submitted = query.song_ids.as_deref().unwrap_or_default();
			tidal_playlist(returned_playlist, Some(submitted), &subsonic_ctx).await
		}
		Err(e) => {
			tracing::error!(error = %e, "Failed to create playlist");
			map_tidal_playlist_error(&e)
		}
	};

	SubsonicResponder(resp)
}

#[derive(Deserialize)]
pub struct DeletePlaylistQuery {
	pub id: String,
}

pub async fn delete_playlist(
	query: QsQuery<DeletePlaylistQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	if subsonic_ctx.use_playlists {
		let id = match Uuid::parse_str(&query.id) {
			Ok(uuid) => uuid,
			Err(_) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					10,
					"Invalid playlist ID format",
				));
			}
		};
		match db.delete_local_playlist(id, &subsonic_ctx.user).await {
			Ok(true) => {}
			Ok(false) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(70, "Playlist not found"));
			}
			Err(e) => {
				tracing::error!(
					playlist_id = %id,
					user = %subsonic_ctx.user,
					error = %e,
					"Failed to delete local playlist"
				);
				return SubsonicResponder(SubsonicResponseWrapper::error(
					0,
					"Failed to delete local playlist",
				));
			}
		}
	} else {
		let api = &subsonic_ctx.tidal_api;
		if let Err(e) = api.delete_playlist(&query.id).await {
			tracing::error!(playlist_id = %query.id, error = %e, "Failed to delete Tidal playlist");
			return SubsonicResponder(map_tidal_playlist_error(&e));
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

#[derive(Deserialize)]
pub struct UpdatePlaylistQuery {
	#[serde(rename = "playlistId")]
	pub playlist_id: String,
	pub name: Option<String>,
	pub description: Option<String>,
	pub comment: Option<String>,
	#[serde(
		rename = "songIdToAdd",
		default,
		deserialize_with = "deserialize_song_ids"
	)]
	pub song_id_to_add: Option<Vec<String>>,
	#[serde(
		rename = "songIndexToRemove",
		default,
		deserialize_with = "deserialize_u32_list"
	)]
	pub song_index_to_remove: Option<Vec<u32>>,
}

pub async fn update_playlist(
	query: QsQuery<UpdatePlaylistQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let query = query.into_inner();
	let api = &subsonic_ctx.tidal_api;
	let desc = query.description.as_deref().or(query.comment.as_deref());
	let updated_name = match validate_optional_playlist_name(query.name.as_deref()) {
		Ok(name) => name,
		Err(msg) => {
			return SubsonicResponder(SubsonicResponseWrapper::error(10, msg));
		}
	};

	if subsonic_ctx.use_playlists {
		let id = match Uuid::parse_str(&query.playlist_id) {
			Ok(uuid) => uuid,
			Err(_) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					10,
					"Invalid playlist ID format",
				));
			}
		};

		let add = query.song_id_to_add.as_deref().unwrap_or_default();
		if let Err((code, msg)) = validate_local_tracks(&subsonic_ctx, add).await {
			return SubsonicResponder(SubsonicResponseWrapper::error(code, msg));
		}
		let tracks = LocalPlaylistTracks::Edit {
			remove: query.song_index_to_remove.as_deref().unwrap_or_default(),
			add,
		};
		if let Err(error) = db
			.update_local_playlist(id, &subsonic_ctx.user, updated_name, desc, tracks)
			.await
		{
			return local_edit_error(id, error);
		}
	} else {
		if let Err(msg) = validate_tidal_metadata(updated_name, desc) {
			return SubsonicResponder(SubsonicResponseWrapper::error(10, msg));
		}
		let indices = query.song_index_to_remove.as_deref().unwrap_or_default();
		let additions = query.song_id_to_add.as_deref().unwrap_or_default();
		let visibility = &subsonic_ctx.visibility;
		let allows =
			(!visibility.is_empty()).then_some(|track: &Track| visibility.allows_track(track));
		if (!indices.is_empty() || !additions.is_empty())
			&& let Err(error) = api
				.update_playlist_tracks(&query.playlist_id, indices, additions, allows)
				.await
		{
			tracing::error!(playlist_id = %query.playlist_id, %error, "Failed to update Tidal playlist tracks");
			return SubsonicResponder(map_tidal_playlist_error(&error));
		}

		if (updated_name.is_some() || desc.is_some())
			&& let Err(e) = api
				.update_playlist(&query.playlist_id, updated_name, desc)
				.await
		{
			tracing::error!(
				playlist_id = %query.playlist_id,
				error = %e,
				"Failed to update Tidal playlist"
			);
			return SubsonicResponder(map_tidal_playlist_error(&e));
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

#[derive(Deserialize)]
pub struct GetPlaylistQuery {
	pub id: String,
}

async fn local_summaries(ctx: &SubsonicContext, playlists: &mut [LocalPlaylistWithCount]) {
	let mut missing = BTreeSet::new();
	for playlist in playlists.iter_mut() {
		let mut total = Some(0i64);
		playlist.track_ids.retain(|&id| {
			if id <= 0 || !ctx.visibility.allows_track_id(id) {
				return false;
			}
			let duration = if let Some(track) = TRACK_CACHE.get(&id) {
				if !ctx.visibility.allows_track(&track) {
					return false;
				}
				Some(track.duration)
			} else {
				TRACK_LENGTHS.get(&id)
			};
			if duration.is_none() && missing.len() < BATCH_SIZE * 6 {
				missing.insert(id);
			}
			total = total.zip(duration).map(|(a, b)| a.saturating_add(b));
			true
		});
		playlist.song_count = playlist.track_ids.len() as i64;
		playlist.duration = total.unwrap_or_default();
	}
	if missing.is_empty() || ctx.tidal_api.user_id().is_none() {
		return;
	}
	let ids: Vec<_> = missing.into_iter().collect();
	let fetch = stream::iter(ids.chunks(BATCH_SIZE)).for_each_concurrent(3, |page| async move {
		if let Ok(lengths) = ctx.tidal_api.track_durations(page).await {
			for (id, duration) in lengths {
				TRACK_LENGTHS.insert(id, duration);
			}
		}
	});
	let _ = tokio::time::timeout(Duration::from_secs(2), fetch).await;
	for playlist in playlists.iter_mut().filter(|p| p.duration == 0) {
		playlist.duration = playlist
			.track_ids
			.iter()
			.try_fold(0i64, |sum, id| {
				let duration = TRACK_LENGTHS
					.get(id)
					.or_else(|| TRACK_CACHE.get(id).map(|t| t.duration))?;
				sum.checked_add(duration)
			})
			.unwrap_or_default();
	}
}

pub async fn get_playlists(
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let api = &subsonic_ctx.tidal_api;
	let mut all_playlists = Vec::new();

	if subsonic_ctx.use_playlists {
		match db.get_local_playlists(&subsonic_ctx.user).await {
			Ok(mut playlists) => {
				local_summaries(&subsonic_ctx, &mut playlists).await;
				all_playlists = playlists
					.into_iter()
					.map(|playlist| {
						map_local_playlist_into_subsonic(playlist, &subsonic_ctx.visibility)
					})
					.collect();
			}
			Err(error) => {
				tracing::error!(%error, "Failed to load local playlists");
				return SubsonicResponder(SubsonicResponseWrapper::error(
					0,
					"Failed to load local playlists",
				));
			}
		}
	} else {
		let user_playlists_fut = async {
			if let Some(user_id) = api.user_id() {
				api.get_user_playlists(user_id).await.ok()
			} else {
				None
			}
		};
		let (playlists_opt, mixes_res) = tokio::join!(
			user_playlists_fut,
			api.get_user_mixes_with_store(db.get_ref())
		);

		if let Some(playlists) = playlists_opt {
			all_playlists.extend(playlists.items.into_iter().map(|playlist| {
				map_tidal_playlist_into_subsonic(playlist, &subsonic_ctx.user, api.user_id())
			}));
		}
		if let Ok(mixes) = mixes_res {
			all_playlists.extend(mixes.iter().cloned().map(mix_playlist));
		}
	}

	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.playlists = Some(Playlists {
		playlist: all_playlists,
	});
	SubsonicResponder(resp)
}

pub async fn get_playlist(
	query: QsQuery<GetPlaylistQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let api = &subsonic_ctx.tidal_api;
	let id = &query.id;
	let response = if subsonic_ctx.use_playlists {
		match Uuid::parse_str(id) {
			Ok(id) => local_playlist(id, &subsonic_ctx, &db).await,
			Err(_) => SubsonicResponseWrapper::error(10, "Invalid playlist ID format"),
		}
	} else if let Some(mix_id) = id.strip_prefix("v2_") {
		match api
			.mix_for_read(mix_id, |id| subsonic_ctx.visibility.allows_track_id(id))
			.await
		{
			Ok(detail) => {
				let (mut songs, _) = ordered_songs(&subsonic_ctx, &detail.track_ids, None).await;
				apply_mix_gains(&mut songs, &detail.track_gains);
				let playlist = mix_playlist(MixPlaylistInfo {
					id: detail.id,
					name: detail.name,
					description: detail.description,
					cover_art: detail.cover_art,
					created: detail.created,
					last_updated: detail.last_updated,
					public_playlist: detail.public_playlist,
					song_count: detail.song_count,
					duration_secs: detail.duration_secs,
				});
				with_entries(playlist, songs, &subsonic_ctx).await
			}
			Err(error) => map_tidal_playlist_error(&error),
		}
	} else {
		let header = if subsonic_ctx.visibility.is_empty() {
			api.playlist_for_read(id).await
		} else {
			api.get_playlist(id).await
		};
		match header {
			Ok(playlist) => tidal_playlist(playlist, None, &subsonic_ctx).await,
			Err(error) => map_tidal_playlist_error(&error),
		}
	};
	SubsonicResponder(response)
}

fn apply_mix_gains(songs: &mut [Song], gains: &MixGains) {
	if gains.is_empty() {
		return;
	}
	for song in songs {
		if let Ok(id) = song.id.parse::<i64>()
			&& let Some(&(gain, peak)) = gains.get(&id)
		{
			let replay = song.replay_gain.get_or_insert_default();
			if replay.track_gain == Some(0.0)
				&& replay.track_peak == Some(0.0)
				&& peak.is_some_and(|v| v > 0.0)
			{
				replay.track_gain = gain;
				replay.track_peak = peak;
				continue;
			}
			replay.track_gain = replay.track_gain.or(gain);
			replay.track_peak = replay.track_peak.or(peak);
		}
	}
}

fn mix_playlist(mix: MixPlaylistInfo) -> SubsonicPlaylist {
	let mut id = mix.id;
	id.insert_str(0, "v2_");
	SubsonicPlaylist {
		id,
		name: mix.name,
		owner: Some(Cow::Borrowed("Tidal")),
		public: mix.public_playlist,
		readonly: true,
		song_count: mix.song_count,
		duration: mix.duration_secs,
		created: mix
			.created
			.map(Cow::Owned)
			.unwrap_or(Cow::Borrowed(EPOCH_CREATED_UTC)),
		changed: mix.last_updated,
		cover_art: mix.cover_art,
		comment: mix.description,
		entry: None,
	}
}

async fn local_playlist(
	id: Uuid,
	ctx: &SubsonicContext,
	db: &DbManager,
) -> SubsonicResponseWrapper {
	match db.get_local_playlist_with_tracks(id, &ctx.user).await {
		Ok(Some((playlist, ids))) => {
			let (songs, _) = ordered_songs(ctx, &ids, None).await;
			with_entries(
				map_local_playlist_into_subsonic(playlist, &ctx.visibility),
				songs,
				ctx,
			)
			.await
		}
		Ok(None) => SubsonicResponseWrapper::error(70, "Playlist not found"),
		Err(error) => {
			tracing::error!(playlist_id = %id, %error, "Failed to load local playlist");
			SubsonicResponseWrapper::error(0, "Failed to load local playlist")
		}
	}
}

async fn tidal_playlist(
	playlist: TidalPlaylist,
	submitted: Option<&[String]>,
	ctx: &SubsonicContext,
) -> SubsonicResponseWrapper {
	let api = &ctx.tidal_api;
	if let Some(ids) = submitted
		&& (ids.is_empty() || ids.len() != playlist.number_of_tracks as usize)
	{
		let playlist = map_tidal_playlist_into_subsonic(playlist, &ctx.user, api.user_id());
		let (songs, _) = ordered_songs(ctx, ids, None).await;
		return with_entries(playlist, songs, ctx).await;
	}
	let tracks = if ctx.visibility.is_empty() {
		api.playlist_tracks_arc(&playlist).await
	} else {
		api.resolved_playlist_tracks_arc(&playlist).await
	};
	let songs = match tracks {
		Ok(tracks) => {
			if ctx.favorites_were_pending()
				&& let Some(reads) = api.pending_favorite_reads()
				&& tracks.iter().any(|track| {
					track.album.artist.is_none()
						&& track.album.artists.as_deref().is_none_or(<[_]>::is_empty)
				}) {
				reads.wait_for_albums(Duration::from_millis(750)).await;
			}
			map_tidal_tracks_ref_batch(
				tracks
					.iter()
					.map(Arc::as_ref)
					.filter(|track| ctx.visibility.allows_track(track)),
				ctx,
				None,
			)
		}
		Err(error) => {
			let Some(ids) = submitted else {
				return map_tidal_playlist_error(&error);
			};
			ordered_songs(ctx, ids, None).await.0
		}
	};
	let playlist = map_tidal_playlist_into_subsonic(playlist, &ctx.user, api.user_id());
	with_entries(playlist, songs, ctx).await
}

async fn with_entries(
	mut playlist: SubsonicPlaylist,
	songs: Vec<Song>,
	ctx: &SubsonicContext,
) -> SubsonicResponseWrapper {
	playlist.song_count = songs.len() as i32;
	playlist.duration = songs.iter().map(|song| song.duration).sum();
	if playlist.cover_art.is_none()
		&& let Some(first) = songs.first()
	{
		playlist.cover_art = Some(first.cover_art.clone());
	}
	playlist.entry = Some(songs);
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.playlist = Some(playlist);
	resp.enrich(ctx).await;
	resp
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn mix_gains_follow_visible_ids_and_only_fill_missing_values() {
		let mut songs = ["32", "11", "32", "7"].map(|id| Song {
			id: id.to_owned(),
			..Default::default()
		});
		songs[0].replay_gain.get_or_insert_default().track_gain = Some(-8.0);
		songs[1].replay_gain.get_or_insert_default().track_peak = Some(0.81);
		let gains = MixGains::from([
			(11, (Some(-2.0), Some(0.97))),
			(15, (Some(-3.0), None)),
			(32, (Some(-5.0), Some(0.93))),
		]);
		apply_mix_gains(&mut songs, &gains);
		let first = songs[0].replay_gain.as_ref().expect("first gain");
		assert_eq!(
			(first.track_gain, first.track_peak),
			(Some(-8.0), Some(0.93))
		);
		let second = songs[1].replay_gain.as_ref().expect("second gain");
		assert_eq!(
			(second.track_gain, second.track_peak),
			(Some(-2.0), Some(0.81))
		);
		let duplicate = songs[2].replay_gain.as_ref().expect("duplicate gain");
		assert_eq!((duplicate.track_gain, duplicate.track_peak), gains[&32]);
		assert!(songs[3].replay_gain.is_none());
	}

	#[test]
	fn mix_metadata_is_preserved_with_readonly_and_visibility_flags() {
		let playlist = mix_playlist(MixPlaylistInfo {
			id: "daily".into(),
			name: "Daily".into(),
			description: None,
			cover_art: None,
			created: Some("2026-01-01T00:00:00Z".into()),
			last_updated: Some("2026-01-02T00:00:00Z".into()),
			public_playlist: Some(false),
			song_count: 15,
			duration_secs: 3723,
		});
		assert_eq!(playlist.id, "v2_daily");
		assert!(playlist.readonly);
		assert_eq!(playlist.public, Some(false));
		assert_eq!(playlist.created, "2026-01-01T00:00:00Z");
		assert_eq!(playlist.changed.as_deref(), Some("2026-01-02T00:00:00Z"));
		assert_eq!(playlist.song_count, 15);
		assert_eq!(playlist.duration, 3723);
	}

	#[test]
	fn update_playlist_query_parses_single_and_repeated_remove_indices() {
		let single: UpdatePlaylistQuery =
			serde_qs::from_str("playlistId=abc&songIndexToRemove=2").expect("parse single");
		assert_eq!(single.song_index_to_remove, Some(vec![2]));

		let repeated: UpdatePlaylistQuery = serde_qs::from_str(
			"playlistId=abc&songIndexToRemove=0&songIndexToRemove=3&songIndexToRemove=1",
		)
		.expect("parse repeated");
		assert_eq!(repeated.song_index_to_remove, Some(vec![0, 3, 1]));

		let comma: UpdatePlaylistQuery =
			serde_qs::from_str("playlistId=abc&songIndexToRemove=4,2,4").expect("parse comma");
		assert_eq!(comma.song_index_to_remove, Some(vec![4, 2, 4]));

		let absent: UpdatePlaylistQuery =
			serde_qs::from_str("playlistId=abc&name=Renamed").expect("parse absent");
		assert_eq!(absent.song_index_to_remove, None);
	}

	#[test]
	fn playlist_writes_reject_invalid_tracks_before_mutation() {
		for invalid in ["0", "-1", "words", "00001", "9999999999999999999"] {
			assert!(
				serde_qs::from_str::<CreatePlaylistQuery>(&format!(
					"name=Test&songId=1&songId={invalid}"
				))
				.is_err()
			);
			assert!(
				serde_qs::from_str::<UpdatePlaylistQuery>(&format!(
					"playlistId=p&songIdToAdd={invalid},1"
				))
				.is_err()
			);
		}
		let ids = serde_qs::from_str::<CreatePlaylistQuery>("name=Test&songId=7,7&songId=9")
			.expect("valid IDs");
		assert_eq!(ids.song_ids.expect("submitted"), ["7", "7", "9"]);
	}

	#[test]
	fn tidal_metadata_limits_count_characters() {
		assert!(validate_tidal_metadata(Some(&"ü".repeat(250)), Some(&"à".repeat(500))).is_ok());
		assert!(validate_tidal_metadata(Some(&"ü".repeat(251)), None).is_err());
		assert!(validate_tidal_metadata(None, Some(&"a".repeat(501))).is_err());
		let invalid = map_tidal_playlist_error(&TidalError::ApiError(400, "hidden".into()));
		assert_eq!(invalid.response.error.as_ref().map(|e| e.code), Some(10));
	}

	#[test]
	fn update_playlist_query_rejects_invalid_remove_indices() {
		assert!(
			serde_qs::from_str::<UpdatePlaylistQuery>("playlistId=abc&songIndexToRemove=nope")
				.is_err()
		);
		assert!(
			serde_qs::from_str::<UpdatePlaylistQuery>("playlistId=abc&songIndexToRemove=-1")
				.is_err()
		);
	}

	#[test]
	fn create_playlist_query_allows_optional_name_when_playlist_id_is_set() {
		let update: CreatePlaylistQuery = serde_qs::from_str("playlistId=pl-1&songId=10&songId=20")
			.expect("parse createPlaylist update");
		assert_eq!(update.playlist_id.as_deref(), Some("pl-1"));
		assert_eq!(update.name, None);
		assert_eq!(
			update.song_ids,
			Some(vec!["10".to_string(), "20".to_string()])
		);

		let create: CreatePlaylistQuery =
			serde_qs::from_str("name=Roadtrip&songId=42").expect("parse createPlaylist new");
		assert_eq!(create.playlist_id, None);
		assert_eq!(create.name.as_deref(), Some("Roadtrip"));
		assert_eq!(create.song_ids, Some(vec!["42".to_string()]));
	}

	#[test]
	fn map_tidal_playlist_error_maps_not_found_to_subsonic_code_70() {
		let not_found =
			map_tidal_playlist_error(&TidalError::ResourceNotFound("Playlist".into(), "1".into()));
		assert_eq!(not_found.response.error.as_ref().map(|e| e.code), Some(70));

		let http_404 = map_tidal_playlist_error(&TidalError::ApiError(404, "Not found".into()));
		assert_eq!(http_404.response.error.as_ref().map(|e| e.code), Some(70));

		let http_500 = map_tidal_playlist_error(&TidalError::ApiError(500, "Server error".into()));
		assert_eq!(http_500.response.error.as_ref().map(|e| e.code), Some(0));
	}

	#[test]
	fn validate_optional_playlist_name_trims_and_rejects_blank() {
		assert_eq!(validate_optional_playlist_name(None), Ok(None));
		assert_eq!(
			validate_optional_playlist_name(Some("  Roadtrip  ")),
			Ok(Some("Roadtrip"))
		);
		assert!(validate_optional_playlist_name(Some("")).is_err());
		assert!(validate_optional_playlist_name(Some("   ")).is_err());
	}
}
