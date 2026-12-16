use std::borrow::Cow;
use std::fmt;

use actix_web::{Responder, web};
use futures_util::future::join_all;
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};
use uuid::Uuid;

use crate::api::subsonic::mapping::{
	map_local_playlist_into_subsonic, map_tidal_playlist_into_subsonic,
	map_tidal_track_into_subsonic_with_starred, map_tidal_tracks_batch,
};
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{
	Playlist as SubsonicPlaylist, Playlists, Song, SubsonicResponseWrapper,
};
use crate::api::subsonic::response::SubsonicResponder;
use crate::tidal::error::TidalError;
use crate::util::http_client::QsQuery;

const PLAYLIST_TRACKS_PAGE_SIZE: u32 = 500;
const MAX_PLAYLIST_TRACK_PAGES: usize = 20;
const EPOCH_CREATED_UTC: &str = "1970-01-01T00:00:00Z";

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

async fn fetch_all_playlist_tracks(
	api: &crate::tidal::api::TidalApi,
	playlist_id: &str,
) -> Result<Vec<crate::tidal::models::entities::Track>, TidalError> {
	fetch_all_playlist_tracks_with(
		PLAYLIST_TRACKS_PAGE_SIZE,
		MAX_PLAYLIST_TRACK_PAGES,
		|limit, offset| async move { api.get_playlist_tracks(playlist_id, limit, offset).await },
	)
	.await
}

async fn fetch_all_playlist_tracks_with<F, Fut>(
	page_size: u32,
	max_pages: usize,
	mut fetch_page: F,
) -> Result<Vec<crate::tidal::models::entities::Track>, TidalError>
where
	F: FnMut(u32, u32) -> Fut,
	Fut: std::future::Future<
			Output = Result<
				crate::tidal::models::SearchResultItems<crate::tidal::models::entities::Track>,
				TidalError,
			>,
		>,
{
	let mut all_tracks = Vec::new();
	let mut offset = 0u32;

	for _ in 0..max_pages {
		let page = fetch_page(page_size, offset).await?;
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

	Ok(all_tracks)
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

fn sort_dedup_indices_desc_in_place(indices: &mut Vec<u32>) {
	indices.sort_unstable_by(|a, b| b.cmp(a));
	indices.dedup();
}

fn map_tidal_playlist_error(err: &TidalError) -> SubsonicResponseWrapper {
	match err {
		TidalError::ResourceNotFound(_, _) | TidalError::ApiError(404, _) => {
			SubsonicResponseWrapper::error(70, "Playlist not found")
		}
		_ => SubsonicResponseWrapper::from_upstream_error(err),
	}
}

#[derive(Deserialize)]
pub struct CreatePlaylistQuery {
	#[serde(rename = "playlistId")]
	pub playlist_id: Option<String>,
	pub name: Option<String>,
	pub description: Option<String>,
	pub comment: Option<String>,
	#[serde(
		rename = "songId",
		default,
		deserialize_with = "crate::util::http_client::deserialize_list"
	)]
	pub song_ids: Option<Vec<String>>,
}

pub async fn create_playlist(
	query: QsQuery<CreatePlaylistQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<crate::db::DbManager>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let desc = query.description.as_deref().or(query.comment.as_deref());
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

			match db
				.update_local_playlist(id, &subsonic_ctx.user, updated_name, desc)
				.await
			{
				Ok(true) => {}
				Ok(false) => {
					return SubsonicResponder(SubsonicResponseWrapper::error(
						70,
						"Playlist not found",
					));
				}
				Err(e) => {
					tracing::error!(
						playlist_id = %id,
						user = %subsonic_ctx.user,
						error = %e,
						"Failed to update local playlist"
					);
					return SubsonicResponder(SubsonicResponseWrapper::error(
						0,
						"Failed to update local playlist",
					));
				}
			}

			let tracks_to_replace = if let Some(ids) = query.song_ids.as_deref() {
				Some(ids)
			} else if updated_name.is_none() && desc.is_none() {
				Some(&[][..])
			} else {
				None
			};

			if let Some(ids) = tracks_to_replace {
				match db
					.replace_local_playlist_tracks(id, &subsonic_ctx.user, ids)
					.await
				{
					Ok(true) => {}
					Ok(false) => {
						return SubsonicResponder(SubsonicResponseWrapper::error(
							70,
							"Playlist not found",
						));
					}
					Err(e) => {
						tracing::error!(
							playlist_id = %id,
							user = %subsonic_ctx.user,
							error = %e,
							"Failed to replace local playlist tracks"
						);
						return SubsonicResponder(SubsonicResponseWrapper::error(
							0,
							"Failed to update local playlist tracks",
						));
					}
				}
			}

			match db.get_local_playlist(id, &subsonic_ctx.user).await {
				Ok(Some(full_playlist)) => {
					let mut resp = SubsonicResponseWrapper::ok();
					resp.response.playlist = Some(map_local_playlist_into_subsonic(full_playlist));
					return SubsonicResponder(resp);
				}
				Ok(None) => {
					return SubsonicResponder(SubsonicResponseWrapper::error(
						70,
						"Playlist not found",
					));
				}
				Err(e) => {
					tracing::error!(
						playlist_id = %id,
						user = %subsonic_ctx.user,
						error = %e,
						"Failed to fetch updated local playlist"
					);
					return SubsonicResponder(SubsonicResponseWrapper::error(
						0,
						"Failed to fetch local playlist",
					));
				}
			}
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

		let replace_tracks = query.song_ids.is_some() || (updated_name.is_none() && desc.is_none());
		if replace_tracks {
			let existing_tracks = match fetch_all_playlist_tracks(api, playlist_id).await {
				Ok(tracks) => tracks,
				Err(e) => {
					tracing::error!(
						playlist_id = %playlist_id,
						error = %e,
						"Failed to load Tidal playlist tracks for replacement"
					);
					return SubsonicResponder(map_tidal_playlist_error(&e));
				}
			};

			for index in (0..existing_tracks.len() as u32).rev() {
				if let Err(e) = api.remove_tracks_from_playlist(playlist_id, index).await {
					tracing::error!(
						playlist_id = %playlist_id,
						index,
						error = %e,
						"Failed to remove existing Tidal playlist track during replacement"
					);
					return SubsonicResponder(map_tidal_playlist_error(&e));
				}
			}

			if let Some(ids) = query.song_ids.as_deref()
				&& !ids.is_empty()
			{
				let ids_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
				if let Err(e) = api.add_tracks_to_playlist(playlist_id, &ids_refs).await {
					tracing::error!(
						playlist_id = %playlist_id,
						error = %e,
						"Failed to add tracks to Tidal playlist during replacement"
					);
					return SubsonicResponder(map_tidal_playlist_error(&e));
				}
			}
		}

		let updated_playlist = api
			.get_playlist(playlist_id)
			.await
			.unwrap_or(existing_playlist);
		let mut resp = SubsonicResponseWrapper::ok();
		resp.response.playlist = Some(map_tidal_playlist_into_subsonic(
			updated_playlist,
			Some(&subsonic_ctx.user),
		));
		return SubsonicResponder(resp);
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
		let resp = match db
			.create_local_playlist(&subsonic_ctx.user, name, desc)
			.await
		{
			Ok(playlist) => {
				if let Some(ids) = &query.song_ids
					&& let Err(e) = db
						.add_tracks_to_local_playlist(playlist.id, &subsonic_ctx.user, ids)
						.await
				{
					tracing::error!(
						playlist_id = %playlist.id,
						user = %subsonic_ctx.user,
						error = %e,
						"Failed to add initial tracks to local playlist"
					);
					return SubsonicResponder(SubsonicResponseWrapper::error(
						0,
						"Failed to add tracks to local playlist",
					));
				}
				let mut resp = SubsonicResponseWrapper::ok();
				if let Ok(Some(full_playlist)) =
					db.get_local_playlist(playlist.id, &subsonic_ctx.user).await
				{
					resp.response.playlist = Some(map_local_playlist_into_subsonic(full_playlist));
				}
				resp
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
				let ids_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
				if let Err(e) = api
					.add_tracks_to_playlist(&returned_playlist.uuid, &ids_refs)
					.await
				{
					tracing::error!(
						playlist_id = %returned_playlist.uuid,
						error = %e,
						"Failed to add initial tracks to Tidal playlist"
					);
					return SubsonicResponder(map_tidal_playlist_error(&e));
				}
				returned_playlist = api
					.get_playlist(&returned_playlist.uuid)
					.await
					.unwrap_or(returned_playlist);
			}
			let mut resp = SubsonicResponseWrapper::ok();
			resp.response.playlist = Some(map_tidal_playlist_into_subsonic(
				returned_playlist,
				Some(&subsonic_ctx.user),
			));
			resp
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
	db: web::Data<crate::db::DbManager>,
) -> impl Responder {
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
		deserialize_with = "crate::util::http_client::deserialize_list"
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
	db: web::Data<crate::db::DbManager>,
) -> impl Responder {
	let mut query = query.into_inner();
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

		let positions_to_remove = match &query.song_index_to_remove {
			Some(indices) => {
				let mut positions = Vec::with_capacity(indices.len());
				for &idx in indices {
					let Ok(pos) = i32::try_from(idx) else {
						return SubsonicResponder(SubsonicResponseWrapper::error(
							10,
							"Invalid song index",
						));
					};
					positions.push(pos);
				}
				Some(positions)
			}
			None => None,
		};

		match db
			.update_local_playlist(id, &subsonic_ctx.user, updated_name, desc)
			.await
		{
			Ok(true) => {}
			Ok(false) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(70, "Playlist not found"));
			}
			Err(e) => {
				tracing::error!(
					playlist_id = %id,
					user = %subsonic_ctx.user,
					error = %e,
					"Failed to update local playlist"
				);
				return SubsonicResponder(SubsonicResponseWrapper::error(
					0,
					"Failed to update local playlist",
				));
			}
		}

		if let Some(positions) = &positions_to_remove {
			match db
				.remove_tracks_from_local_playlist(id, &subsonic_ctx.user, positions)
				.await
			{
				Ok(true) => {}
				Ok(false) => {
					return SubsonicResponder(SubsonicResponseWrapper::error(
						70,
						"Playlist not found",
					));
				}
				Err(e) => {
					tracing::error!(
						playlist_id = %id,
						user = %subsonic_ctx.user,
						error = %e,
						"Failed to remove tracks from local playlist"
					);
					return SubsonicResponder(SubsonicResponseWrapper::error(
						0,
						"Failed to remove tracks from local playlist",
					));
				}
			}
		}

		if let Some(ids) = &query.song_id_to_add {
			match db
				.add_tracks_to_local_playlist(id, &subsonic_ctx.user, ids)
				.await
			{
				Ok(true) => {}
				Ok(false) => {
					return SubsonicResponder(SubsonicResponseWrapper::error(
						70,
						"Playlist not found",
					));
				}
				Err(e) => {
					tracing::error!(
						playlist_id = %id,
						user = %subsonic_ctx.user,
						error = %e,
						"Failed to add tracks to local playlist"
					);
					return SubsonicResponder(SubsonicResponseWrapper::error(
						0,
						"Failed to add tracks to local playlist",
					));
				}
			}
		}
	} else {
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

		if let Some(ref mut indices) = query.song_index_to_remove {
			sort_dedup_indices_desc_in_place(indices);
			for &index in indices.iter() {
				if let Err(e) = api
					.remove_tracks_from_playlist(&query.playlist_id, index)
					.await
				{
					tracing::error!(
						playlist_id = %query.playlist_id,
						index,
						error = %e,
						"Failed to remove track from Tidal playlist"
					);
					return SubsonicResponder(map_tidal_playlist_error(&e));
				}
			}
		}

		if let Some(ids) = &query.song_id_to_add
			&& !ids.is_empty()
		{
			let ids_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
			if let Err(e) = api
				.add_tracks_to_playlist(&query.playlist_id, &ids_refs)
				.await
			{
				tracing::error!(
					playlist_id = %query.playlist_id,
					error = %e,
					"Failed to add tracks to Tidal playlist"
				);
				return SubsonicResponder(map_tidal_playlist_error(&e));
			}
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok())
}

#[derive(Deserialize)]
pub struct GetPlaylistQuery {
	pub id: String,
}

pub async fn get_playlists(
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	db: web::Data<crate::db::DbManager>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let mut all_playlists = Vec::new();

	if subsonic_ctx.use_playlists {
		if let Ok(playlists) = db.get_local_playlists(&subsonic_ctx.user).await {
			all_playlists.reserve(playlists.len());
			for p in playlists {
				all_playlists.push(map_local_playlist_into_subsonic(p));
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
		let (playlists_opt, mixes_res) = tokio::join!(user_playlists_fut, api.get_user_mixes());

		if let Some(playlists_result) = playlists_opt {
			all_playlists.reserve(playlists_result.items.len());
			for p in playlists_result.items {
				all_playlists.push(map_tidal_playlist_into_subsonic(
					p,
					Some(&subsonic_ctx.user),
				));
			}
		}

		if let Ok(mixes) = mixes_res {
			let fetch_futures = mixes
				.iter()
				.map(|mix| async move { api.get_openapi_playlist_detail(&mix.id).await.ok() });
			let details = join_all(fetch_futures).await;

			all_playlists.reserve(details.len());
			for detail in details.into_iter().flatten() {
				let mut id = String::with_capacity(3 + detail.id.len());
				id.push_str("v2_");
				id.push_str(&detail.id);
				all_playlists.push(SubsonicPlaylist {
					id,
					name: detail.name,
					owner: Some(Cow::Borrowed("Tidal")),
					public: Some(false),
					song_count: detail.song_count,
					duration: detail.duration_secs,
					created: Cow::Borrowed(EPOCH_CREATED_UTC),
					changed: None,
					cover_art: detail.cover_art,
					comment: detail.description,
					entry: None,
				});
			}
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
	db: web::Data<crate::db::DbManager>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let playlist_id = query.0.id;

	if let Some(actual_id) = playlist_id.strip_prefix("v2_") {
		let resp = match api.get_openapi_playlist_detail(actual_id).await {
			Ok(detail) => {
				let ctx = &*subsonic_ctx;
				let cover = detail.cover_art;
				let starred_lookup = ctx.starred_lookup();
				let starred_ref = &starred_lookup;

				let songs = crate::util::fetch_concurrently(detail.track_ids, 50, |track_id| async move {
					let track_id_i64 = track_id
						.parse::<i64>()
						.map_err(|e| tracing::error!(track_id = %track_id, error = ?e, "Failed to parse mix track ID"))
						.ok()?;
					let track = api
						.get_track(track_id_i64)
						.await
						.map_err(|e| tracing::warn!(track_id = %track_id_i64, error = ?e, "Failed to fetch track for mix playlist"))
						.ok()?;
					if !ctx.visibility.allows_track(&track) {
						return None;
					}
					let starred = starred_ref.read();
					Some(map_tidal_track_into_subsonic_with_starred(
						track, &starred, None, None,
					))
				})
				.await;

				let mut sub_playlist = SubsonicPlaylist {
					id: playlist_id,
					name: detail.name,
					owner: Some(Cow::Borrowed("Tidal")),
					public: Some(false),
					song_count: detail.song_count,
					duration: detail.duration_secs,
					created: Cow::Borrowed(EPOCH_CREATED_UTC),
					changed: None,
					cover_art: cover,
					comment: detail.description,
					entry: Some(songs),
				};
				set_playlist_entries(&mut sub_playlist);
				let mut resp = SubsonicResponseWrapper::ok();
				resp.response.playlist = Some(sub_playlist);
				resp
			}
			Err(e) => {
				tracing::warn!(playlist_id = %actual_id, error = %e, "Failed to fetch v2 mix playlist");
				SubsonicResponseWrapper::error(70, "Mix playlist not found")
			}
		};
		return SubsonicResponder(resp);
	}

	if subsonic_ctx.use_playlists {
		let id = match Uuid::parse_str(&playlist_id) {
			Ok(uuid) => uuid,
			Err(_) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(
					10,
					"Invalid playlist ID format",
				));
			}
		};

		match db.get_local_playlist(id, &subsonic_ctx.user).await {
			Ok(Some(playlist)) => {
				let mut sub_playlist = map_local_playlist_into_subsonic(playlist);

				if let Ok(track_ids) = db.get_local_playlist_tracks(id, &subsonic_ctx.user).await {
					let ctx = &*subsonic_ctx;
					let starred_lookup = ctx.starred_lookup();
					let starred_ref = &starred_lookup;

					let songs = crate::util::fetch_concurrently(track_ids, 50, |track_id| async move {
						let track_id_i64 = track_id
							.parse::<i64>()
							.map_err(|e| tracing::error!(track_id = %track_id, error = ?e, "Failed to parse track ID"))
							.ok()?;
						let track = api
							.get_track(track_id_i64)
							.await
							.map_err(|e| tracing::warn!(track_id = %track_id_i64, error = ?e, "Failed to fetch track for playlist"))
							.ok()?;
						if !ctx.visibility.allows_track(&track) {
							return None;
						}
						let starred = starred_ref.read();
						Some(map_tidal_track_into_subsonic_with_starred(
							track, &starred, None, None,
						))
					})
					.await;

					sub_playlist.entry = Some(songs);
					set_playlist_entries(&mut sub_playlist);
				}

				let mut resp = SubsonicResponseWrapper::ok();
				resp.response.playlist = Some(sub_playlist);
				return SubsonicResponder(resp);
			}
			Ok(None) => {
				return SubsonicResponder(SubsonicResponseWrapper::error(70, "Playlist not found"));
			}
			Err(e) => {
				tracing::error!(
					playlist_id = %id,
					user = %subsonic_ctx.user,
					error = %e,
					"Failed to load local playlist"
				);
				return SubsonicResponder(SubsonicResponseWrapper::error(
					0,
					"Failed to load local playlist",
				));
			}
		}
	} else if let Ok(playlist) = api.get_playlist(&playlist_id).await {
		let mut sub_playlist = map_tidal_playlist_into_subsonic(playlist, Some(&subsonic_ctx.user));

		if let Ok(tracks) = fetch_all_playlist_tracks(api, &playlist_id).await {
			let songs = map_tidal_tracks_batch(
				tracks
					.into_iter()
					.filter(|item| subsonic_ctx.visibility.allows_track(item)),
				&subsonic_ctx,
				None,
				true,
			);

			sub_playlist.entry = Some(songs);
			set_playlist_entries(&mut sub_playlist);
		}

		let mut resp = SubsonicResponseWrapper::ok();
		resp.response.playlist = Some(sub_playlist);
		return SubsonicResponder(resp);
	}

	SubsonicResponder(SubsonicResponseWrapper::error(70, "Playlist not found"))
}

fn set_playlist_entries(playlist: &mut SubsonicPlaylist) {
	let Some(entries) = &playlist.entry else {
		return;
	};
	playlist.song_count = entries.len() as i32;
	playlist.duration = entries.iter().map(|song: &Song| song.duration).sum();
}

#[cfg(test)]
mod tests {
	use super::*;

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
	fn sort_dedup_indices_desc_prevents_shift_bugs() {
		let mut vals = vec![0, 3, 1, 3, 0];
		sort_dedup_indices_desc_in_place(&mut vals);
		assert_eq!(vals, vec![3, 1, 0]);

		let mut empty = Vec::new();
		sort_dedup_indices_desc_in_place(&mut empty);
		assert!(empty.is_empty());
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

	#[tokio::test]
	async fn fetch_all_playlist_tracks_paginates_across_pages() {
		use crate::tidal::models::SearchResultItems;
		use crate::tidal::models::entities::Track;

		let offsets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let offsets_clone = offsets.clone();

		let tracks = fetch_all_playlist_tracks_with(500, 10, move |_limit, offset| {
			let offsets = offsets_clone.clone();
			async move {
				offsets.lock().unwrap().push(offset);
				let total = 240usize;
				let start = offset as usize;
				let end = (start + 100).min(total);
				let items = (start..end)
					.map(|i| Track {
						id: i as i64 + 1,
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
		.await
		.expect("pagination should succeed");

		assert_eq!(tracks.len(), 240);
		assert_eq!(*offsets.lock().unwrap(), vec![0, 100, 200]);
	}
}
