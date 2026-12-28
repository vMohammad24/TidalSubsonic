use super::album_tracks::{TrackSource, shared_track};
use super::openapi::{Document, Index, Link, Replacement, Resource, TRACK_INCLUDE, prefixed};
use super::pagination::{Pager, page};
use super::{
	CollectionPage, TidalApi, best_artwork_url_owned, encode_path_segment, playlist_public,
};
use crate::error::TidalError;
use crate::models::{
	MixEndpointResponse, MixIncluded, MixPlaylistInfo, MixPlaylistResource, Playlist,
	PlaylistAttributesV2, PlaylistDetail, PlaylistDetailIncluded, PlaylistItemKind as ItemKind,
	PlaylistItems as Items, PlaylistLinks as Links, SearchResultItems, Track,
};
use crate::session::ApiVersion;
use crate::stack_buf::{IntBuf, StackStr};
use futures_util::stream::{self, StreamExt};
use reqwest::Method;
use serde::{Deserialize, Serialize, Serializer, de::IgnoredAny};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

const MIX_CONCURRENCY: usize = 8;
const MAX_MIX_CONTINUATIONS: usize = 32;
const MAX_PLAYLIST_CONTINUATIONS: usize = 512;

pub struct MixTotals {
	pub id: String,
	pub last_updated: String,
	pub song_count: i32,
	pub duration_secs: i64,
}

impl MixTotals {
	fn matches(&self, id: &str, revision: Option<&str>) -> bool {
		self.id == id
			&& self.song_count > 0
			&& self.duration_secs > 0
			&& revision == Some(self.last_updated.as_str())
			&& !self.last_updated.is_empty()
	}

	pub(super) fn needs_update(saved: &[Self], mixes: &[MixPlaylistInfo]) -> bool {
		let mut changed = saved.len() != mixes.len();
		for mix in mixes {
			if mix.song_count <= 0
				|| mix.duration_secs <= 0
				|| mix
					.last_updated
					.as_deref()
					.is_none_or(|s| chrono::DateTime::parse_from_rfc3339(s).is_err())
			{
				return false;
			}
			changed |= !saved.iter().any(|t| {
				t.matches(&mix.id, mix.last_updated.as_deref())
					&& t.song_count == mix.song_count
					&& t.duration_secs == mix.duration_secs
			});
		}
		changed
	}
}

pub trait MixTotalsStore: Sync {
	fn load(&self, user_id: i64, country: &str) -> impl Future<Output = Vec<MixTotals>> + Send;
	fn save(
		&self,
		user_id: i64,
		country: &str,
		mixes: &[MixPlaylistInfo],
	) -> impl Future<Output = ()> + Send;
}

impl MixTotalsStore for () {
	async fn load(&self, _: i64, _: &str) -> Vec<MixTotals> {
		Vec::new()
	}

	async fn save(&self, _: i64, _: &str, _: &[MixPlaylistInfo]) {}
}

#[derive(Deserialize)]
struct MixEntry {
	#[serde(rename = "type")]
	kind: MixEntryKind,
	item: MixTrack,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MixEntryKind {
	Track,
	Video,
}

#[derive(Deserialize)]
struct MixTrack {
	id: i64,
	duration: i64,
}

#[derive(Deserialize)]
struct PlaylistDocument {
	data: PlaylistResource,
	included: Option<Vec<PlaylistDetailIncluded>>,
}

#[derive(Deserialize)]
struct PlaylistResource {
	id: String,
	attributes: PlaylistAttributesV2,
	relationships: Option<PlaylistRelationships>,
}

#[derive(Deserialize)]
struct PlaylistRelationships {
	items: Option<Items>,
}

const MUTATION_BATCH: usize = 50;
const ALL_TRACKS: Option<fn(&Track) -> bool> = None;
const PLAYLIST_PARAMS: [(&str, &str); 2] = [("include", "coverArt"), ("includeLinkage", "owners")];
static TRACKS_INCLUDE: LazyLock<String> = LazyLock::new(|| prefixed("items", TRACK_INCLUDE));

fn track_params() -> [(&'static str, &'static str); 3] {
	[
		("include", TRACKS_INCLUDE.as_str()),
		("replaceMedia", "items"),
		("includeLinkage", "items.credits.artist"),
	]
}

fn playlist_path(id: &str, items: bool) -> Result<StackStr<96>, TidalError> {
	let mut path = StackStr::new();
	path.push_str("/playlists/");
	path.push_str(&encode_path_segment(id)?);
	if items {
		path.push_str("/relationships/items");
	}
	Ok(path)
}

fn decode_playlist(index: &Index<'_>, data: Resource) -> Result<Playlist, TidalError> {
	index
		.decode_playlist(data)
		.ok_or_else(|| TidalError::Unexpected("Invalid Tidal playlist".into()))
}

fn playlist_track(index: &Index<'_>, id: &str) -> Result<Track, TidalError> {
	index
		.track(id)
		.ok_or_else(|| TidalError::Unexpected("Missing Tidal playlist track".into()))
}

#[derive(Serialize)]
struct Payload<T> {
	data: T,
}

#[derive(Serialize)]
struct PlaylistChange<'a> {
	r#type: &'static str,
	#[serde(skip_serializing_if = "Option::is_none")]
	id: Option<&'a str>,
	attributes: PlaylistFields<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistFields<'a> {
	#[serde(skip_serializing_if = "Option::is_none")]
	name: Option<&'a str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	description: Option<&'a str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	access_type: Option<&'static str>,
}

#[derive(Serialize)]
struct Occurrence {
	r#type: &'static str,
	id: String,
	meta: OccurrenceMeta,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OccurrenceMeta {
	item_id: String,
}

#[derive(Serialize)]
struct AddPayload<T> {
	data: T,
	meta: AddOptions,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AddOptions {
	on_duplicates: &'static str,
}

struct AddTracks<'a, S>(&'a [S]);

impl<S: AsRef<str>> Serialize for AddTracks<'_, S> {
	fn serialize<T: Serializer>(&self, serializer: T) -> Result<T::Ok, T::Error> {
		#[derive(Serialize)]
		struct TrackId<'a> {
			r#type: &'static str,
			id: &'a str,
		}

		serializer.collect_seq(self.0.iter().map(|id| TrackId {
			r#type: "tracks",
			id: id.as_ref(),
		}))
	}
}

#[derive(Deserialize)]
struct AddResult {
	data: Vec<Link>,
	meta: Option<AddMeta>,
}

#[derive(Deserialize)]
struct AddMeta {
	#[serde(default)]
	skipped: Vec<IgnoredAny>,
}

impl TidalApi {
	async fn walk_playlist_tracks(
		&self,
		path: &str,
		first: Option<Items>,
		max_continuations: usize,
		lengths: Option<&HashMap<String, i64>>,
		mut visit: impl FnMut(String, i64),
	) -> Result<(), TidalError> {
		let mut page = match first {
			Some(items) if items.data.is_some() => items,
			_ => {
				let include = [("include", "items")];
				self.session
					.request(
						Method::GET,
						path,
						lengths.is_some().then_some(&include[..]),
						None,
						ApiVersion::OpenApi,
					)
					.await?
			}
		};
		let mut seen = HashSet::new();
		let mut page_lengths = HashMap::new();
		loop {
			page_lengths.clear();
			for resource in page.included.into_iter().flatten() {
				if let PlaylistDetailIncluded::Track { id, attributes } = resource
					&& let Some(duration) = attributes
						.duration
						.as_deref()
						.and_then(Self::playlist_duration)
				{
					page_lengths.insert(id, duration);
				}
			}
			let items = page
				.data
				.ok_or_else(|| TidalError::Unexpected("Missing Tidal playlist items".into()))?;
			for item in items {
				if matches!(item.kind, ItemKind::Track) {
					let seconds = match lengths {
						Some(durations) => durations
							.get(&item.id)
							.or_else(|| page_lengths.get(&item.id))
							.copied()
							.filter(|length| *length > 0)
							.ok_or_else(|| {
								TidalError::Unexpected("Missing mix track duration".into())
							})?,
						None => 0,
					};
					visit(item.id, seconds);
				}
			}
			let Some(cursor) = page.links.map(Links::cursor).transpose()?.flatten() else {
				return Ok(());
			};
			if seen.len() >= max_continuations || seen.contains(&cursor) {
				return Err(TidalError::Unexpected(
					"Invalid Tidal playlist pagination".into(),
				));
			}
			let query = [("page[cursor]", cursor.as_str()), ("include", "items")];
			let params = if lengths.is_some() {
				&query[..]
			} else {
				&query[..1]
			};
			page = self
				.session
				.request(Method::GET, path, Some(params), None, ApiVersion::OpenApi)
				.await?;
			seen.insert(cursor);
		}
	}

	pub(super) async fn fetch_mix_endpoint(
		&self,
		endpoint: &'static str,
		saved: &[MixTotals],
	) -> Result<Vec<MixPlaylistInfo>, TidalError> {
		let response = self
			.session
			.request::<MixEndpointResponse>(
				Method::GET,
				endpoint,
				Some(&[("include", "items,items.coverArt")]),
				None,
				ApiVersion::OpenApi,
			)
			.await?;
		let mut covers = HashMap::new();
		let mut lengths = HashMap::new();
		let mut playlists = Vec::new();
		for item in response.included.into_iter().flatten() {
			match item {
				MixIncluded::Playlist(playlist) => playlists.push(playlist),
				MixIncluded::Artwork { id, attributes } => {
					if let Some(url) = best_artwork_url_owned(attributes) {
						covers.insert(id, url);
					}
				}
				MixIncluded::Track { id, attributes } => {
					if let Some(length) = attributes
						.duration
						.as_deref()
						.and_then(Self::playlist_duration)
					{
						lengths.insert(id, length);
					}
				}
				MixIncluded::Unknown => {}
			}
		}
		let mixes = stream::iter(playlists)
			.map(|pl| self.mix_summary(pl, &covers, &lengths, saved))
			.buffered(MIX_CONCURRENCY)
			.collect()
			.await;
		Ok(mixes)
	}

	async fn mix_summary(
		&self,
		pl: MixPlaylistResource,
		covers: &HashMap<String, String>,
		lengths: &HashMap<String, i64>,
		saved: &[MixTotals],
	) -> MixPlaylistInfo {
		let attrs = pl.attributes;
		let mut count = attrs.number_of_track_items.or(attrs.number_of_items);
		let mut duration = attrs.duration.as_deref().and_then(Self::playlist_duration);
		let (cover, items) = pl
			.relationships
			.map(|r| (r.cover_art, r.items))
			.unwrap_or_default();
		if (count.is_none() || duration.is_none()) && count != Some(0) {
			let prior = saved.iter().find(|t| {
				t.matches(&pl.id, attrs.last_modified_at.as_deref())
					&& count.is_none_or(|n| n == t.song_count)
					&& duration.is_none_or(|n| n == t.duration_secs)
			});
			let totals = if let Some(prior) = prior {
				Ok((prior.song_count, prior.duration_secs))
			} else {
				self.mix_totals(
					&pl.id,
					items.map(|p| *p),
					duration.is_none().then_some(lengths),
				)
				.await
			};
			match totals {
				Ok((tracks, seconds)) if count.is_none_or(|n| n == tracks) => {
					count.get_or_insert(tracks);
					duration.get_or_insert(seconds);
				}
				Ok(_) => tracing::debug!("Inconsistent mix totals"),
				Err(error) => tracing::debug!(%error, "Skipped incomplete mix totals"),
			}
		}
		MixPlaylistInfo {
			id: pl.id,
			name: attrs.name.unwrap_or_else(|| "Mix".to_string()),
			description: attrs.description,
			created: attrs.created_at,
			last_updated: attrs.last_modified_at,
			public_playlist: playlist_public(attrs.access_type.as_deref()),
			song_count: count.unwrap_or_default(),
			duration_secs: duration.unwrap_or_default(),
			cover_art: cover
				.and_then(|c| c.data)
				.and_then(|data| data.into_iter().next())
				.and_then(|link| covers.get(&link.id).cloned()),
		}
	}

	async fn mix_totals(
		&self,
		id: &str,
		first: Option<Items>,
		lengths: Option<&HashMap<String, i64>>,
	) -> Result<(i32, i64), TidalError> {
		if first.as_ref().is_none_or(|p| p.data.is_none())
			&& let Some(totals) = self.bulk_mix_totals(id).await?
		{
			return Ok(totals);
		}
		let path = playlist_path(id, true)?;
		let mut tracks = 0i32;
		let mut seconds = 0i64;
		self.walk_playlist_tracks(
			path.as_str(),
			first,
			MAX_MIX_CONTINUATIONS,
			lengths,
			|_, length| {
				tracks = tracks.saturating_add(1);
				seconds = seconds.saturating_add(length);
			},
		)
		.await?;
		Ok((tracks, seconds))
	}

	async fn bulk_mix_totals(&self, id: &str) -> Result<Option<(i32, i64)>, TidalError> {
		let mut path = StackStr::<96>::new();
		path.push_str("/mixes/");
		path.push_str(&encode_path_segment(id)?);
		path.push_str("/items");
		let page = match self
			.session
			.request::<CollectionPage<MixEntry>>(
				Method::GET,
				path.as_str(),
				Some(&[("limit", "100"), ("offset", "0")]),
				None,
				ApiVersion::V1,
			)
			.await
		{
			Ok(page) => page,
			Err(
				TidalError::ResourceNotFound(..) | TidalError::ApiError(400 | 405 | 410 | 422, _),
			) => return Ok(None),
			Err(TidalError::Parse(error)) if error.is_data() => return Ok(None),
			Err(error) => return Err(error),
		};
		if page.offset != Some(0)
			|| page.items.len() > 100
			|| page.limit.is_some_and(|n| n < page.items.len() as i32)
			|| page.total_number_of_items != Some(page.items.len() as i32)
		{
			return Ok(None);
		}
		Ok(page
			.items
			.iter()
			.filter(|row| matches!(row.kind, MixEntryKind::Track))
			.try_fold((0, 0i64), |(n, seconds), row| {
				(row.item.id > 0 && row.item.duration > 0).then_some(())?;
				Some((n + 1, seconds.checked_add(row.item.duration)?))
			}))
	}

	pub async fn get_openapi_playlist_detail(
		&self,
		playlist_id: &str,
	) -> Result<PlaylistDetail, TidalError> {
		let playlist_id = encode_path_segment(playlist_id)?;
		let mut path = StackStr::<96>::new();
		path.push_str("/playlists/");
		path.push_str(&playlist_id);
		let doc = self
			.session
			.request::<PlaylistDocument>(
				Method::GET,
				path.as_str(),
				Some(&[("include", "coverArt"), ("includeLinkage", "items")]),
				None,
				ApiVersion::OpenApi,
			)
			.await?;
		let attrs = doc.data.attributes;
		let duration = attrs.duration.as_deref().and_then(Self::playlist_duration);
		let mut lengths = HashMap::new();
		let mut cover_art = None;
		for item in doc.included.into_iter().flatten() {
			match item {
				PlaylistDetailIncluded::Artwork { attributes } if cover_art.is_none() => {
					cover_art = best_artwork_url_owned(attributes);
				}
				PlaylistDetailIncluded::Track { id, attributes } if duration.is_none() => {
					if let Some(seconds) = attributes
						.duration
						.as_deref()
						.and_then(Self::playlist_duration)
					{
						lengths.insert(id, seconds);
					}
				}
				_ => {}
			}
		}

		path.push_str("/relationships/items");
		let first = doc.data.relationships.and_then(|r| r.items);
		let mut track_ids =
			Vec::with_capacity(attrs.number_of_items.unwrap_or_default().clamp(0, 10000) as usize);
		if attrs.number_of_items != Some(0)
			|| first.as_ref().is_some_and(|page| page.data.is_some())
		{
			self.walk_playlist_tracks(
				path.as_str(),
				first,
				MAX_PLAYLIST_CONTINUATIONS,
				None,
				|id, _| track_ids.push(id),
			)
			.await?;
		}
		Ok(PlaylistDetail {
			id: doc.data.id,
			name: attrs.name,
			description: attrs.description,
			created: attrs.created,
			last_updated: attrs.last_updated,
			public_playlist: playlist_public(attrs.access_type.as_deref()),
			song_count: i32::try_from(track_ids.len()).unwrap_or(i32::MAX),
			duration_secs: duration.unwrap_or_else(|| {
				track_ids
					.iter()
					.filter_map(|id| lengths.get(id))
					.copied()
					.fold(0, i64::saturating_add)
			}),
			cover_art,
			track_ids,
		})
	}

	pub async fn get_user_playlists(
		&self,
		user_id: i64,
	) -> Result<SearchResultItems<Playlist>, TidalError> {
		let items = if self.user_id() == Some(user_id) && user_id > 0 {
			self.owned_playlists(user_id)
				.await?
				.into_iter()
				.map(|header| Arc::unwrap_or_clone(header).1)
				.collect()
		} else {
			self.fetch_user_playlists(user_id).await?
		};
		let count = i32::try_from(items.len()).ok();
		Ok(SearchResultItems {
			items,
			limit: count,
			offset: Some(0),
			total_number_of_items: count,
		})
	}

	pub(super) async fn fetch_user_playlists(
		&self,
		user_id: i64,
	) -> Result<Vec<Playlist>, TidalError> {
		let mut user = IntBuf::new();
		let params = [
			("filter[owners.id]", user.format_i64(user_id)),
			("sort", "name"),
			PLAYLIST_PARAMS[0],
			PLAYLIST_PARAMS[1],
		];
		let mut items = Vec::new();
		let mut pager = Pager::default();
		loop {
			let doc = page::<Vec<Resource>>(self, "/playlists", &params, pager.cursor()).await?;
			let index = Index::new(&doc.included);
			items.reserve(doc.data.len());
			for resource in doc.data {
				items.push(decode_playlist(&index, resource)?);
			}
			if !pager.advance(doc.links)? {
				break;
			}
		}
		Ok(items)
	}

	pub async fn get_playlist(&self, playlist_id: &str) -> Result<Playlist, TidalError> {
		let path = playlist_path(playlist_id, false)?;
		let doc = page::<Resource>(self, path.as_str(), &PLAYLIST_PARAMS, None).await?;
		if doc.data.id != playlist_id.trim_matches(' ') {
			return Err(TidalError::Unexpected("Mismatched Tidal playlist".into()));
		}
		decode_playlist(&Index::new(&doc.included), doc.data)
	}

	async fn walk_playlist_links(
		&self,
		path: &str,
		params: &[(&str, &str)],
		end: usize,
		mut visit: impl FnMut(usize, Link, &Index<'_>) -> Result<(), TidalError>,
	) -> Result<Option<i32>, TidalError> {
		let mut pager = Pager::default();
		let mut count = 0;
		let mut received = 0;
		let mut expected = None;
		loop {
			let doc = page::<Vec<Link>>(self, path, params, pager.cursor()).await?;
			if let Some(total) = doc.meta.total {
				let total = usize::try_from(total)
					.map_err(|_| TidalError::Unexpected("Invalid Tidal playlist length".into()))?;
				if expected.replace(total).is_some_and(|old| old != total) {
					return Err(TidalError::Unexpected(
						"Tidal playlist length changed".into(),
					));
				}
			}
			received += doc.data.len();
			let index = Index::with_metadata(self, &doc.included);
			for link in doc.data {
				match link.kind.as_str() {
					"videos" => continue,
					"tracks" if !link.id.is_empty() => {}
					_ => return Err(TidalError::Unexpected("Invalid Tidal playlist item".into())),
				}
				if count < end {
					visit(count, link, &index)?;
				}
				count += 1;
			}
			if !pager.advance(doc.links)? {
				if expected.is_some_and(|total| total != received) {
					return Err(TidalError::Unexpected("Incomplete Tidal playlist".into()));
				}
				return Ok(i32::try_from(count).ok());
			}
			if count >= end {
				return Ok(None);
			}
		}
	}

	pub(super) async fn fetch_large_playlist_tracks(
		&self,
		playlist: &Playlist,
	) -> Result<Vec<Arc<Track>>, TidalError> {
		let page = self
			.v1_ordered_tracks(
				TrackSource::Playlist(&playlist.uuid),
				u32::MAX,
				0,
				Some(playlist.number_of_tracks),
				shared_track,
			)
			.await?;
		self.checked_playlist_tracks(playlist, page).await
	}

	pub(super) async fn checked_playlist_tracks(
		&self,
		playlist: &Playlist,
		page: Option<SearchResultItems<Arc<Track>>>,
	) -> Result<Vec<Arc<Track>>, TidalError> {
		if let Some(page) = page
			&& usize::try_from(playlist.number_of_tracks) == Ok(page.items.len())
		{
			return Ok(page.items);
		}
		let tracks = self.fetch_playlist_tracks(&playlist.uuid).await?;
		if usize::try_from(playlist.number_of_tracks) != Ok(tracks.len()) {
			return Err(TidalError::Unexpected(
				"Tidal playlist length changed".into(),
			));
		}
		Ok(tracks)
	}

	pub async fn get_playlist_tracks(
		&self,
		playlist_id: &str,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Track>, TidalError> {
		if limit != 0
			&& offset.saturating_add(limit) > super::OPENAPI_PAGE_SIZE
			&& let Some(page) = self
				.v1_ordered_tracks(
					TrackSource::Playlist(playlist_id),
					limit,
					offset,
					None,
					std::convert::identity,
				)
				.await?
		{
			return Ok(page);
		}
		let path = playlist_path(playlist_id, true)?;
		let mut items = Vec::with_capacity(limit.min(64) as usize);
		let end = (offset as usize).saturating_add(limit as usize);
		let total = if limit == 0 {
			Some(self.get_playlist(playlist_id).await?.number_of_tracks)
		} else {
			self.walk_playlist_links(
				path.as_str(),
				&track_params(),
				end,
				|position, link, index| {
					if position >= offset as usize {
						items.push(playlist_track(index, &link.id)?);
					}
					Ok(())
				},
			)
			.await?
		};
		Ok(SearchResultItems {
			items,
			offset: i32::try_from(offset).ok(),
			limit: i32::try_from(limit).ok(),
			total_number_of_items: total,
		})
	}

	pub(super) async fn fetch_playlist_tracks(
		&self,
		playlist_id: &str,
	) -> Result<Vec<Arc<Track>>, TidalError> {
		let path = playlist_path(playlist_id, true)?;
		let mut tracks = Vec::new();
		self.walk_playlist_links(
			path.as_str(),
			&track_params(),
			usize::MAX,
			|_, link, index| {
				tracks.push(shared_track(playlist_track(index, &link.id)?));
				Ok(())
			},
		)
		.await?;
		Ok(tracks)
	}

	pub async fn get_all_playlist_tracks(
		&self,
		playlist_id: &str,
	) -> Result<Vec<Track>, TidalError> {
		Ok(self
			.get_playlist_tracks(playlist_id, u32::MAX, 0)
			.await?
			.items)
	}

	pub async fn create_playlist(
		&self,
		title: &str,
		description: Option<&str>,
	) -> Result<Playlist, TidalError> {
		let body = Payload {
			data: PlaylistChange {
				r#type: "playlists",
				id: None,
				attributes: PlaylistFields {
					name: Some(title),
					description,
					access_type: Some("UNLISTED"),
				},
			},
		};
		let doc: Document<Resource> = self
			.session
			.request_json(Method::POST, "/playlists", None, &body, ApiVersion::OpenApi)
			.await?;
		self.forget_playlist_order();
		decode_playlist(&Index::new(&doc.included), doc.data)
	}

	pub async fn delete_playlist(&self, playlist_id: &str) -> Result<(), TidalError> {
		let path = playlist_path(playlist_id, false)?;
		self.session
			.request::<IgnoredAny>(
				Method::DELETE,
				path.as_str(),
				None,
				None,
				ApiVersion::OpenApi,
			)
			.await?;
		self.forget_playlist_tracks(playlist_id).await;
		Ok(())
	}

	pub async fn update_playlist(
		&self,
		playlist_id: &str,
		title: Option<&str>,
		description: Option<&str>,
	) -> Result<(), TidalError> {
		let path = playlist_path(playlist_id, false)?;
		if title.is_none() && description.is_none() {
			return Ok(());
		}
		let body = Payload {
			data: PlaylistChange {
				r#type: "playlists",
				id: Some(playlist_id.trim_matches(' ')),
				attributes: PlaylistFields {
					name: title,
					description,
					access_type: None,
				},
			},
		};
		let result = self
			.session
			.request_json::<IgnoredAny, _>(
				Method::PATCH,
				path.as_str(),
				None,
				&body,
				ApiVersion::OpenApi,
			)
			.await;
		self.forget_playlist_tracks(playlist_id).await;
		result.map(|_| ())
	}

	async fn append_tracks<S: AsRef<str>>(&self, path: &str, ids: &[S]) -> Result<(), TidalError> {
		if ids.iter().any(|id| id.as_ref().trim().is_empty()) {
			return Err(TidalError::Unexpected(
				"Empty Tidal playlist track id".into(),
			));
		}
		for batch in ids.chunks(MUTATION_BATCH) {
			let body = AddPayload {
				data: AddTracks(batch),
				meta: AddOptions {
					on_duplicates: "ADD",
				},
			};
			let result: AddResult = self
				.session
				.request_json(Method::POST, path, None, &body, ApiVersion::OpenApi)
				.await?;
			if result.meta.is_some_and(|meta| !meta.skipped.is_empty())
				|| result.data.len() != batch.len()
				|| result
					.data
					.iter()
					.zip(batch)
					.any(|(entry, id)| entry.kind != "tracks" || entry.id != id.as_ref())
			{
				return Err(TidalError::Unexpected(
					"Incomplete Tidal playlist addition".into(),
				));
			}
		}
		Ok(())
	}

	pub async fn add_tracks_to_playlist<S: AsRef<str>>(
		&self,
		playlist_id: &str,
		track_ids: &[S],
	) -> Result<(), TidalError> {
		let path = playlist_path(playlist_id, true)?;
		let result = self.append_tracks(path.as_str(), track_ids).await;
		if !track_ids.is_empty() {
			self.forget_playlist_tracks(playlist_id).await;
		}
		result
	}

	async fn playlist_occurrences(
		&self,
		path: &str,
		allows: Option<impl Fn(&Track) -> bool>,
	) -> Result<Vec<Occurrence>, TidalError> {
		let mut occurrences = Vec::new();
		let mut hidden = Vec::new();
		let params = allows.as_ref().map(|_| track_params());
		self.walk_playlist_links(
			path,
			params.as_slice().as_flattened(),
			usize::MAX,
			|_, link, index| {
				let item_id = link
					.meta
					.item_id
					.filter(|id| !id.is_empty() && id.len() <= 36)
					.ok_or_else(|| {
						TidalError::Unexpected("Missing Tidal playlist occurrence".into())
					})?;
				if let Some(allows) = &allows
					&& !allows(&playlist_track(index, &link.id)?)
				{
					hidden.push(item_id);
					return Ok(());
				}
				let id = match link.meta.replacement {
					Some(Replacement::Replaced { original }) => {
						if original.kind != "tracks" || original.id.is_empty() {
							return Err(TidalError::Unexpected(
								"Invalid original playlist track".into(),
							));
						}
						original.id
					}
					_ => link.id,
				};
				occurrences.push(Occurrence {
					r#type: "tracks",
					id,
					meta: OccurrenceMeta { item_id },
				});
				Ok(())
			},
		)
		.await?;
		let mut seen = HashSet::with_capacity(occurrences.len() + hidden.len());
		if occurrences
			.iter()
			.map(|entry| &entry.meta.item_id)
			.chain(&hidden)
			.any(|item_id| !seen.insert(item_id))
		{
			return Err(TidalError::Unexpected(
				"Repeated Tidal playlist occurrence".into(),
			));
		}
		Ok(occurrences)
	}

	async fn delete_occurrences(
		&self,
		path: &str,
		entries: &[Occurrence],
	) -> Result<(), TidalError> {
		for data in entries.chunks(MUTATION_BATCH) {
			self.session
				.request_json::<IgnoredAny, _>(
					Method::DELETE,
					path,
					None,
					&Payload { data },
					ApiVersion::OpenApi,
				)
				.await?;
		}
		Ok(())
	}

	pub async fn remove_tracks_from_playlist(
		&self,
		playlist_id: &str,
		index: u32,
	) -> Result<(), TidalError> {
		self.remove_playlist_tracks(playlist_id, &[index]).await
	}

	pub async fn remove_playlist_tracks(
		&self,
		playlist_id: &str,
		indices: &[u32],
	) -> Result<(), TidalError> {
		self.remove_playlist_indices(playlist_id, indices, ALL_TRACKS)
			.await
	}

	pub async fn remove_visible_playlist_tracks(
		&self,
		playlist_id: &str,
		indices: &[u32],
		allows: impl Fn(&Track) -> bool,
	) -> Result<(), TidalError> {
		self.remove_playlist_indices(playlist_id, indices, Some(allows))
			.await
	}

	async fn remove_playlist_indices(
		&self,
		playlist_id: &str,
		indices: &[u32],
		allows: Option<impl Fn(&Track) -> bool>,
	) -> Result<(), TidalError> {
		let path = playlist_path(playlist_id, true)?;
		if indices.is_empty() {
			return Ok(());
		}
		let mut entries = self.playlist_occurrences(path.as_str(), allows).await?;
		let positions: HashSet<_> = indices.iter().map(|&i| i as usize).collect();
		if positions.iter().any(|&i| i >= entries.len()) {
			return Err(TidalError::Unexpected(
				"Invalid Tidal playlist track index".into(),
			));
		}
		let mut index = 0;
		entries.retain(|_| {
			let selected = positions.contains(&index);
			index += 1;
			selected
		});
		let result = self.delete_occurrences(path.as_str(), &entries).await;
		self.forget_playlist_tracks(playlist_id).await;
		result
	}

	pub async fn replace_playlist_tracks<S: AsRef<str>>(
		&self,
		playlist_id: &str,
		track_ids: &[S],
	) -> Result<(), TidalError> {
		let path = playlist_path(playlist_id, true)?;
		let entries = self.playlist_occurrences(path.as_str(), ALL_TRACKS).await?;
		let result = match self.append_tracks(path.as_str(), track_ids).await {
			Ok(()) => self.delete_occurrences(path.as_str(), &entries).await,
			Err(error) => Err(error),
		};
		self.forget_playlist_tracks(playlist_id).await;
		result
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use serde_json::{Value, json};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};

	#[tokio::test]
	async fn unchanged_mix_totals_reuse_the_revision_but_get_fresh_headers() {
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			seen.fetch_add(1, Ordering::SeqCst);
			async move {
				if req.path.starts_with("/userDailyMixes/me?") {
					assert!(req.path.contains("items.coverArt"));
					assert!(!req.path.contains("items.items"));
					return MockResponse::json(
						200,
						r#"{"included":[
						{"type":"playlists","id":"a","attributes":{"name":"Renamed",
						 "lastModifiedAt":"2026-12-27T02:00:00Z"}},
						{"type":"playlists","id":"b","attributes":{"name":"Updated",
						 "lastModifiedAt":"2026-12-28T02:00:00Z"}}
					]}"#,
					);
				}
				assert!(req.path.starts_with("/mixes/b/items?"));
				assert!(req.path.contains("limit=100&offset=0"));
				MockResponse::json(
					200,
					r#"{"offset":0,"limit":100,"totalNumberOfItems":3,"items":[
					{"type":"track","item":{"id":15,"duration":31}},
					{"type":"video","item":{"id":16,"duration":40}},
					{"type":"track","item":{"id":15,"duration":31}}
				]}"#,
				)
			}
		})
		.await;
		let saved = ["a", "b"].map(|id| MixTotals {
			id: id.into(),
			last_updated: "2026-12-27T02:00:00Z".into(),
			song_count: 40,
			duration_secs: 8901,
		});
		let api = browsing_api(&server, "US");
		let mixes = api
			.fetch_mix_endpoint("/userDailyMixes/me", &saved)
			.await
			.expect("mixes");
		assert_eq!(mixes.len(), 2);
		assert_eq!(mixes[0].name, "Renamed");
		assert_eq!((mixes[0].song_count, mixes[0].duration_secs), (40, 8901));
		assert_eq!((mixes[1].song_count, mixes[1].duration_secs), (2, 62));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
		assert!(MixTotals::needs_update(&saved, &mixes));
		assert!(!MixTotals::needs_update(&saved[..1], &mixes[..1]));
	}

	#[tokio::test]
	async fn incomplete_bulk_mixes_restart_from_the_first_public_page() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/mixes/") {
				return MockResponse::json(
					200,
					r#"{"offset":0,"totalNumberOfItems":2,
					"items":[{"type":"track","item":{"id":1,"duration":30}}]}"#,
				);
			}
			assert!(req.path.starts_with("/playlists/a/relationships/items?"));
			assert!(req.path.contains("include=items"));
			assert!(!req.path.contains("cursor"));
			MockResponse::json(
				200,
				r#"{"data":[{"type":"tracks","id":"2"}],
				"included":[{"type":"tracks","id":"2","attributes":{"duration":"PT25S"}}]}"#,
			)
		})
		.await;
		let api = browsing_api(&server, "US");
		let totals = api
			.mix_totals("a", None, Some(&HashMap::new()))
			.await
			.expect("fallback");
		assert_eq!(totals, (1, 25));
	}

	#[tokio::test]
	async fn missing_mix_durations_do_not_persist_partial_sums() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/userDailyMixes/") {
				return MockResponse::json(
					200,
					r#"{"included":[{"type":"playlists","id":"missing",
					"attributes":{"lastModifiedAt":"2026-12-27T02:00:00Z"}}]}"#,
				);
			}
			if req.path.starts_with("/mixes/") {
				return MockResponse::json(404, "{}");
			}
			MockResponse::json(
				200,
				r#"{"data":[{"type":"tracks","id":"1"},{"type":"tracks","id":"2"}],
				"included":[{"type":"tracks","id":"1","attributes":{"duration":"PT30S"}}]}"#,
			)
		})
		.await;
		let api = browsing_api(&server, "US");
		let mixes = api
			.fetch_mix_endpoint("/userDailyMixes/me", &[])
			.await
			.expect("headers");
		assert_eq!(mixes[0].duration_secs, 0);
		assert!(!MixTotals::needs_update(&[], &mixes));
	}

	#[tokio::test]
	async fn mix_continuations_run_concurrently_in_playlist_order() {
		let group = Arc::new(tokio::sync::Barrier::new(MIX_CONCURRENCY));
		let server = MockServer::start(move |req: MockRequest| {
			let group = Arc::clone(&group);
			async move {
				if req.path.starts_with("/userDailyMixes/") {
					let playlists = (0..MIX_CONCURRENCY)
						.map(|n| {
							json!({
								"type": "playlists", "id": n.to_string(),
								"attributes": {"duration": "PT1M"},
								"relationships": {"items": {"data": [{"type": "tracks","id": "1"}],
									"links": {"meta": {"nextCursor": "more"}}}}
							})
						})
						.collect::<Vec<_>>();
					return MockResponse::json(200, json!({"included": playlists}).to_string());
				}
				group.wait().await;
				if req.path.starts_with("/playlists/0/") {
					tokio::time::sleep(std::time::Duration::from_millis(10)).await;
				}
				MockResponse::json(200, r#"{"data":[{"type":"tracks","id":"2"}]}"#)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let mixes = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			api.fetch_mix_endpoint("/userDailyMixes/me", &[]),
		)
		.await
		.expect("concurrent reads")
		.expect("mixes");
		assert_eq!(mixes.len(), MIX_CONCURRENCY);
		for (n, mix) in mixes.iter().enumerate() {
			assert_eq!(mix.id, n.to_string());
			assert_eq!(mix.song_count, 2);
		}
	}

	#[tokio::test]
	async fn mixes_reuse_nested_tracks_and_fetch_only_missing_totals() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if n == 0 {
					assert!(!req.path.contains("items.items"));
					return MockResponse::json(
						200,
						r#"{"included":[
							{"type":"playlists","id":"mix","attributes":{"name":"Daily"},
								"relationships":{"items":{
									"data":[{"type":"tracks","id":"a"},{"type":"videos","id":"b"},
										{"type":"tracks","id":"a"}],
									"links":{"meta":{"nextCursor":"next+1"}}}}},
							{"type":"playlists","id":"known","attributes":{
								"duration":"PT4M","numberOfItems":17,"numberOfTrackItems":16},
								"relationships":{"items":{"data":[{"type":"tracks","id":"a"}],
									"links":{"meta":{"nextCursor":"unused"}}}}},
							{"type":"tracks","id":"a","attributes":{"duration":"PT1M"}}
						]}"#,
					);
				}
				assert!(req.path.starts_with("/playlists/mix/relationships/items?"));
				assert!(req.path.contains("include=items"));
				assert!(req.path.contains("page%5Bcursor%5D=next%2B1"));
				MockResponse::json(
					200,
					r#"{"data":[{"type":"tracks","id":"c"},{"type":"tracks","id":"a"}],
					"included":[{"type":"tracks","id":"c","attributes":{"duration":"PT15S"}}]}"#,
				)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let mixes = api
			.fetch_mix_endpoint("/userDailyMixes/me", &[])
			.await
			.expect("mixes");
		assert_eq!(mixes[0].song_count, 4);
		assert_eq!(mixes[0].duration_secs, 195);
		assert_eq!(mixes[1].song_count, 16);
		assert_eq!(mixes[1].duration_secs, 240);
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn mix_cursor_loops_keep_known_totals_and_discard_partial_counts() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/userDailyMixes/me?") {
				return MockResponse::json(
					200,
					r#"{"included":[{"type":"playlists","id":"m","attributes":{"duration":"PT2M"},
						"relationships":{"items":{"data":[{"type":"tracks","id":"a"}],
						"links":{"meta":{"nextCursor":"loop"}}}}}]}"#,
				);
			}
			assert!(!req.path.contains("include=items"));
			MockResponse::json(
				200,
				r#"{"data":[{"type":"tracks","id":"b"}],"links":{"meta":{"nextCursor":"loop"}}}"#,
			)
		})
		.await;
		let api = browsing_api(&server, "US");
		let mixes = api
			.fetch_mix_endpoint("/userDailyMixes/me", &[])
			.await
			.expect("mixes");
		assert_eq!(mixes[0].song_count, 0);
		assert_eq!(mixes[0].duration_secs, 120);
	}

	#[tokio::test]
	async fn playlist_relationships_keep_order_and_duplicates_across_pages() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				match n {
					0 => {
						assert!(req.path.starts_with("/playlists/m-1?"));
						assert!(req.path.contains("includeLinkage=items"));
						assert!(req.path.contains("include=coverArt"));
						MockResponse::json(
							200,
							r#"{
							"data":{"id":"m-1","type":"playlists",
								"attributes":{"name":"Mix 1","numberOfItems":5},
								"relationships":{"items":{
									"data":[{"type":"tracks","id":"2"},{"type":"videos","id":"7"},
										{"type":"tracks","id":"1"}],
									"links":{"meta":{"nextCursor":"b+1="}}}}},
							"included":[
								{"type":"tracks","id":"1","attributes":{"duration":"PT1M"}},
								{"type":"artworks","id":"a","attributes":{"files":[
									{"href":"https://example.com/cover","meta":{"width":320,"height":320}}]}},
								{"type":"tracks","id":"2","attributes":{"duration":"PT30S"}}
							]}"#,
						)
					}
					1 => {
						assert!(req.path.starts_with("/playlists/m-1/relationships/items?"));
						assert!(
							req.path.contains("page%5Bcursor%5D=b%2B1%3D"),
							"{}",
							req.path
						);
						MockResponse::json(
							200,
							r#"{
							"data":[{"id":"2","type":"tracks"}],
							"links":{"next":"https://example.com/other?page%5Bcursor%5D=c%3D"}}"#,
						)
					}
					_ => {
						assert!(req.path.starts_with("/playlists/m-1/relationships/items?"));
						assert!(req.path.contains("page%5Bcursor%5D=c%3D"), "{}", req.path);
						MockResponse::json(200, r#"{"data":[{"id":"1","type":"tracks"}]}"#)
					}
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let detail = api
			.get_openapi_playlist_detail("m-1")
			.await
			.expect("playlist detail");
		assert_eq!(detail.track_ids, ["2", "1", "2", "1"]);
		assert_eq!(detail.song_count, 4);
		assert_eq!(detail.duration_secs, 180);
		assert_eq!(
			detail.cover_art.as_deref(),
			Some("https://example.com/cover")
		);
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn playlist_missing_linkage_fetches_first_page_and_rejects_cursor_loops() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if n == 0 {
					return MockResponse::json(
						200,
						r#"{"data":{"id":"m","attributes":{"name":"Mix"}}}"#,
					);
				}
				assert!(req.path.starts_with("/playlists/m/relationships/items?"));
				assert_eq!(req.path.contains("page%5Bcursor%5D=loop"), n == 2);
				MockResponse::json(
					200,
					r#"{
					"data":[{"type":"tracks","id":"1"}],"links":{"meta":{"nextCursor":"loop"}}}"#,
				)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let failure = api
			.get_openapi_playlist_detail("m")
			.await
			.expect_err("repeated cursor");
		assert!(matches!(failure, TidalError::Unexpected(_)));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn playlist_page_error_does_not_return_partial_tracks() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/playlists/m?") {
				return MockResponse::json(
					200,
					r#"{"data":{"id":"m","attributes":{"name":"Mix"},
					"relationships":{"items":{"data":[{"type":"tracks","id":"1"}],
					"links":{"meta":{"nextCursor":"other"}}}}}}"#,
				);
			}
			MockResponse::json(404, r#"{"error":"not_found"}"#)
		})
		.await;
		let api = browsing_api(&server, "US");
		let result = api.get_openapi_playlist_detail("m").await;
		assert!(matches!(result, Err(TidalError::ResourceNotFound(..))));
	}

	fn assert_openapi(req: &MockRequest) {
		assert_eq!(req.headers["authorization"], "Bearer tok");
		assert_eq!(req.headers["accept"], "application/vnd.api+json");
		assert!(req.path.contains("countryCode=US"));
		if !req.body.is_empty() {
			assert_eq!(req.headers["content-type"], "application/vnd.api+json");
		}
	}

	#[tokio::test]
	async fn user_playlists_preserve_identity_visibility_and_cover_across_cursors() {
		let server = MockServer::start(|req: MockRequest| async move {
			assert_openapi(&req);
			assert_eq!(req.method, "GET");
			assert!(req.path.starts_with("/playlists?"));
			assert!(req.path.contains("filter%5Bowners.id%5D=77"));
			assert!(req.path.contains("sort=name"));
			assert!(req.path.contains("include=coverArt"));
			assert!(req.path.contains("includeLinkage=owners"));
			let body = if req.path.contains("page%5Bcursor%5D=a%2B1") {
				r#"{"data":[{"type":"playlists","id":"b","attributes":{
					"name":"B","numberOfItems":3,"numberOfVideoItems":1,"accessType":"PUBLIC"}}]}"#
			} else {
				r#"{"data":[{"type":"playlists","id":"a","attributes":{
					"name":"A","playlistType":"USER","numberOfItems":5,"numberOfTrackItems":3,
					"duration":"PT2M7S","accessType":"UNLISTED","description":"Saved",
					"createdAt":"2025-01-01","lastModifiedAt":"2025-01-02"},
					"relationships":{"owners":{"data":[{"id":"77","type":"users"}]},
						"coverArt":{"data":[{"type":"artworks","id":"art"}]}}}],
					"included":[{"type":"artworks","id":"art","attributes":{
						"files":[{"href":"https://example.org/art"}]}}],
					"links":{"meta":{"nextCursor":"a+1"}}}"#
			};
			MockResponse::json(200, body)
		})
		.await;
		let api = browsing_api(&server, "US");
		let page = api
			.get_user_playlists(77)
			.await
			.expect("complete playlists");
		assert_eq!(page.offset, Some(0));
		assert_eq!(page.total_number_of_items, Some(2));
		let first = &page.items[0];
		assert_eq!(first.uuid, "a");
		assert_eq!(first.creator.as_ref().map(|owner| owner.id), Some(77));
		assert_eq!(first.playlist_type.as_deref(), Some("USER"));
		assert_eq!(first.number_of_tracks, 3);
		assert_eq!(first.duration, 127);
		assert_eq!(first.public_playlist, Some(false));
		assert_eq!(first.created.as_deref(), Some("2025-01-01"));
		assert_eq!(first.last_updated.as_deref(), Some("2025-01-02"));
		assert_eq!(first.description.as_deref(), Some("Saved"));
		assert_eq!(
			first.custom_image_url.as_deref(),
			Some("https://example.org/art")
		);
		assert_eq!(page.items[1].uuid, "b");
		assert_eq!(page.items[1].number_of_tracks, 2);
		assert_eq!(page.items[1].public_playlist, Some(true));
	}

	#[tokio::test]
	async fn playlist_metadata_uses_exact_json_api_payloads_and_preserves_visibility() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert_openapi(&req);
				let path = req.path.split('?').next().expect("playlist path");
				let resource = r#"{"data":{"type":"playlists","id":"p+1",
					"attributes":{"name":"Test","numberOfTrackItems":4,"accessType":"UNLISTED"}}}"#;
				match (call, req.method.as_str(), path) {
					(0, "POST", "/playlists") => {
						let body: Value = serde_json::from_str(&req.body).expect("create");
						assert_eq!(
							body,
							json!({"data":{"type":"playlists",
							"attributes":{"name":"Test","accessType":"UNLISTED"}}})
						);
						MockResponse::json(201, resource)
					}
					(1, "GET", "/playlists/p%2B1") => {
						assert!(req.path.contains("includeLinkage=owners"));
						MockResponse::json(200, resource)
					}
					(2 | 3, "PATCH", "/playlists/p%2B1") => {
						let body: Value = serde_json::from_str(&req.body).expect("patch");
						let attrs = if call == 2 {
							json!({"name":"Test & Play"})
						} else {
							json!({"description":""})
						};
						assert_eq!(
							body,
							json!({"data":{"type":"playlists",
							"id":"p+1","attributes":attrs}})
						);
						MockResponse::json(200, resource)
					}
					(4, "DELETE", "/playlists/p%2B1") => {
						assert!(req.body.is_empty());
						MockResponse::json(200, r#"{"links":{"self":"/playlists/p+1"}}"#)
					}
					_ => panic!("unexpected request"),
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let pl = api.create_playlist("Test", None).await.expect("created");
		assert_eq!(pl.public_playlist, Some(false));
		let tracks = api
			.get_playlist_tracks(&pl.uuid, 0, 0)
			.await
			.expect("totals");
		assert_eq!(tracks.total_number_of_items, Some(4));
		api.update_playlist(&pl.uuid, Some("Test & Play"), None)
			.await
			.expect("title");
		api.update_playlist(&pl.uuid, None, Some(""))
			.await
			.expect("clear description");
		api.delete_playlist(&pl.uuid).await.expect("deleted");
		assert!(api.delete_playlist("../bad").await.is_err());
		assert_eq!(calls.load(Ordering::SeqCst), 5);
	}

	fn playlist_page(last: bool) -> String {
		let id = if last { "2" } else { "1" };
		let data = if last {
			json!([{"id":"2","type":"tracks"}])
		} else {
			json!([{"id":"2","type":"tracks"},{"id":"9","type":"videos"},
				{"id":"1","type":"tracks"}])
		};
		let links = if last {
			json!({})
		} else {
			json!({"meta":{"nextCursor":"next"}})
		};
		let track = |id| {
			json!({"id":id,"type":"tracks","attributes":{
			"title":"Track","duration":"PT1M","explicit":false,"availability":[]},"relationships":{
				"artists":{"data":[{"id":"7","type":"artists"}]},
				"albums":{"data":[{"id":"8","type":"albums",
					"meta":{"trackNumber":3,"volumeNumber":1}}]}}})
		};
		let mut included = vec![
			track(id),
			json!({"id":"7","type":"artists","attributes":{"name":"Artist"}}),
			json!({"id":"8","type":"albums","attributes":{"title":"Record"},"relationships":{
				"artists":{"data":[{"id":"7","type":"artists"}]}}}),
		];
		if !last {
			included.push(track("2"));
		}
		json!({"data":data,"links":links,"included":included}).to_string()
	}

	fn v1_page(offset: u32, limit: u32, total: u32, ids: &[i64]) -> Value {
		crate::api::relations::fixtures::v1_tracks(20, offset, limit, total, ids)
	}

	#[tokio::test]
	async fn large_playlist_reads_every_track_in_one_request() -> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
				assert_eq!(req.method, "GET");
				assert_eq!(req.headers["authorization"], "Bearer tok");
				assert!(req.path.starts_with("/playlists/p%2B1/tracks?"));
				assert!(req.path.ends_with("&limit=1000&offset=0"));
				let ids = (0..574).map(|i| 10 + i % 73).collect::<Vec<_>>();
				MockResponse::json(200, v1_page(0, 1000, 574, &ids).to_string())
			}
		})
		.await;
		let api = browsing_api(&server, "GB");
		let playlist = Playlist {
			uuid: "p+1".into(),
			number_of_tracks: 574,
			..Default::default()
		};
		let tracks = api.fetch_large_playlist_tracks(&playlist).await?;
		assert!(
			tracks
				.iter()
				.map(|track| track.id)
				.eq((0..574).map(|i| 10 + i % 73))
		);
		assert_eq!(calls.load(Ordering::Relaxed), 1);
		Ok(())
	}

	#[tokio::test]
	async fn large_playlist_windows_follow_received_counts_and_stop_at_the_requested_end()
	-> Result<(), TidalError> {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/playlists/p/tracks?"));
			let page = if req.path.ends_with("&limit=3&offset=21") {
				v1_page(21, 2, 99, &[4])
			} else if req.path.ends_with("&limit=2&offset=22") {
				v1_page(22, 2, 99, &[6, 4])
			} else if req.path.ends_with("&limit=1000&offset=0") {
				v1_page(0, 2, 3, &[6, 4])
			} else {
				assert!(req.path.ends_with("&limit=1000&offset=2"));
				v1_page(2, 2, 3, &[6])
			};
			MockResponse::json(200, page.to_string())
		})
		.await;
		let api = browsing_api(&server, "US");
		let page = api.get_playlist_tracks("p", 3, 21).await?;
		assert_eq!(page.total_number_of_items, Some(99));
		assert_eq!(page.limit, Some(3));
		assert_eq!(page.offset, Some(21));
		assert!(page.items.iter().map(|track| track.id).eq([4, 6, 4]));
		let all = api.get_all_playlist_tracks("p").await?;
		assert!(all.iter().map(|track| track.id).eq([6, 4, 6]));
		Ok(())
	}

	#[tokio::test]
	async fn invalid_large_playlist_pages_restart_without_mixing_or_caching_partial_tracks()
	-> Result<(), TidalError> {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.contains("/relationships/items?") {
				return MockResponse::json(
					200,
					playlist_page(req.path.contains("page%5Bcursor%5D=next")),
				);
			}
			assert!(req.path.contains("/tracks?"));
			let page = if req.path.ends_with("&offset=0") {
				v1_page(0, 2, 3, &[97025134, 97025135])
			} else {
				assert!(req.path.ends_with("&offset=2"));
				match req.path.split('/').nth(2) {
					Some("total") => v1_page(2, 2, 4, &[3]),
					Some("offset") => v1_page(0, 2, 3, &[3]),
					Some("empty") => v1_page(2, 2, 3, &[]),
					Some("overflow") => v1_page(2, 2, 3, &[3, 4]),
					Some("malformed") => json!({"items":null}),
					Some("missing") => json!({"items":[],"limit":2,"offset":2}),
					Some("artist") => {
						let mut page = v1_page(2, 2, 3, &[3]);
						page["items"][0]["artist"]["name"] = json!(" ");
						page
					}
					_ => v1_page(2, 2, 3, &[0]),
				}
			};
			MockResponse::json(200, page.to_string())
		})
		.await;
		let api = browsing_api(&server, "GB");
		for id in [
			"total",
			"offset",
			"empty",
			"overflow",
			"malformed",
			"missing",
			"artist",
			"id",
		] {
			let playlist = Playlist {
				uuid: id.into(),
				number_of_tracks: 3,
				..Default::default()
			};
			let tracks = api.fetch_large_playlist_tracks(&playlist).await?;
			assert!(tracks.iter().map(|track| track.id).eq([2, 1, 2]), "{id}");
		}
		assert!(!super::super::TRACK_CACHE.contains_key(&97025134));
		Ok(())
	}

	#[tokio::test]
	async fn stale_playlist_summaries_reject_mismatched_complete_lists() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/playlists/p/tracks?") {
				return MockResponse::json(200, v1_page(0, 1000, 1, &[6]).to_string());
			}
			assert!(req.path.starts_with("/playlists/p/relationships/items?"));
			MockResponse::json(
				200,
				playlist_page(req.path.contains("page%5Bcursor%5D=next")),
			)
		})
		.await;
		let api = browsing_api(&server, "GB");
		let playlist = Playlist {
			uuid: "p".into(),
			number_of_tracks: 24,
			..Default::default()
		};
		assert!(matches!(
			api.fetch_large_playlist_tracks(&playlist).await,
			Err(TidalError::Unexpected(_))
		));
	}

	#[tokio::test]
	async fn large_playlist_reads_never_retry_denials_or_unsafe_paths_via_openapi() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::Relaxed);
			async move {
				if req.path.starts_with("/playlists/denied/tracks?") {
					MockResponse::json(403, "{}")
				} else {
					assert!(req.path.starts_with("/playlists/throttled/tracks?"));
					MockResponse::json(429, "{}").with_header("Retry-After", "120")
				}
			}
		})
		.await;
		let api = browsing_api(&server, "GB");
		assert!(matches!(
			api.get_all_playlist_tracks("denied").await,
			Err(TidalError::ApiError(403, _))
		));
		assert!(matches!(
			api.get_all_playlist_tracks("throttled").await,
			Err(TidalError::RateLimitAfter(_))
		));
		assert!(api.get_all_playlist_tracks("../bad").await.is_err());
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn playlist_track_windows_follow_link_order_skip_videos_and_preserve_duplicates() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/playlists/p/tracks?") {
				return MockResponse::json(405, "{}");
			}
			assert_openapi(&req);
			assert!(req.path.starts_with("/playlists/p/relationships/items?"));
			assert!(req.path.contains("include=items%2Citems.artists"));
			assert!(req.path.contains("items.albums.coverArt"));
			assert!(req.path.contains("replaceMedia=items"));
			MockResponse::json(
				200,
				playlist_page(req.path.contains("page%5Bcursor%5D=next")),
			)
		})
		.await;
		let api = browsing_api(&server, "US");
		let tracks = api.get_all_playlist_tracks("p").await.expect("all tracks");
		assert_eq!(tracks.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1, 2]);
		assert_eq!(tracks[0].album.title, "Record");
		assert_eq!(tracks[0].track_number, 3);
		let page = api.get_playlist_tracks("p", 2, 1).await.expect("window");
		assert_eq!(page.items, tracks[1..]);
		assert_eq!(page.total_number_of_items, Some(3));
		assert_eq!(page.offset, Some(1));
		assert_eq!(page.limit, Some(2));
	}

	#[tokio::test]
	async fn playlist_readers_share_one_revision_and_reload_after_edits() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let count = Arc::clone(&observed);
			async move {
				if req.method == "POST" {
					return MockResponse::json(200, r#"{"data":[{"id":"7","type":"tracks"}]}"#);
				}
				count.fetch_add(1, Ordering::Relaxed);
				MockResponse::json(
					200,
					playlist_page(req.path.contains("page%5Bcursor%5D=next")),
				)
			}
		})
		.await;
		let mut api = browsing_api(&server, "GB");
		Arc::get_mut(&mut api.session)
			.expect("unique session")
			.user_id = Some(8123501);
		let mut playlist = Playlist {
			uuid: "fbcdf135-d7d3-41f0-a9b3-27415e7b39ea".into(),
			last_updated: Some("2026-12-27T20:00:00Z".into()),
			number_of_tracks: 3,
			..Default::default()
		};
		let (a, b) = tokio::try_join!(
			api.playlist_tracks_arc(&playlist),
			api.playlist_tracks_arc(&playlist),
		)
		.expect("coalesced");
		assert!(Arc::ptr_eq(&a, &b));
		assert!(a.iter().map(|t| t.id).eq([2, 1, 2]));
		let header = api
			.playlist_for_read(&playlist.uuid)
			.await
			.expect("cached header");
		assert_eq!(header.uuid, playlist.uuid);
		assert_eq!(header.last_updated, playlist.last_updated);
		assert_eq!(calls.load(Ordering::Relaxed), 2);
		playlist.last_updated = Some("2026-12-27T20:00:00.004Z".into());
		let revised = api
			.playlist_tracks_arc(&playlist)
			.await
			.expect("new timestamp");
		assert!(!Arc::ptr_eq(&a, &revised));
		assert_eq!(
			api.playlist_for_read(&playlist.uuid)
				.await
				.expect("new header")
				.last_updated,
			playlist.last_updated
		);
		api.add_tracks_to_playlist(&playlist.uuid, &["7"])
			.await
			.expect("edit");
		let edited = api.playlist_tracks_arc(&playlist).await.expect("reloaded");
		assert!(!Arc::ptr_eq(&edited, &revised));
		assert_eq!(calls.load(Ordering::Relaxed), 6);
	}

	#[tokio::test]
	async fn unavailable_tracks_keep_missing_artist_ids_and_playlist_positions() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/playlists/p/tracks?") {
				return MockResponse::json(405, "{}");
			}
			assert!(req.path.contains("replaceMedia=items"));
			let mut page: Value = serde_json::from_str(&playlist_page(false)).expect("playlist");
			page["links"] = json!({});
			page["data"][0]["meta"] = json!({"replacement":{"status":"NOT_REPLACED"}});
			page["included"][3]["relationships"]["artists"]["data"][0]["id"] = json!("98712367");
			MockResponse::json(200, page.to_string())
		})
		.await;
		let tracks = browsing_api(&server, "US")
			.get_all_playlist_tracks("p")
			.await
			.expect("tracks");
		assert_eq!(tracks.len(), 2);
		assert_eq!(tracks[0].artist.id, 98712367);
		assert_eq!(tracks[0].artist.name, "Unknown Artist");
		assert_eq!(tracks[1].id, 1);
	}

	#[tokio::test]
	async fn unresolved_playlist_tracks_error_instead_of_shifting_positions() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/playlists/p/tracks?") {
				return MockResponse::json(405, "{}");
			}
			if req.path.contains("page%5Bcursor%5D=next") {
				return MockResponse::json(
					200,
					r#"{"data":[
					{"id":"5","type":"tracks","meta":{"itemId":"unavailable"}}]}"#,
				);
			}
			MockResponse::json(200, playlist_page(false))
		})
		.await;
		let api = browsing_api(&server, "US");
		assert!(matches!(
			api.get_all_playlist_tracks("p").await,
			Err(TidalError::Unexpected(_))
		));
	}

	#[tokio::test]
	async fn playlist_replacement_preserves_duplicates_and_only_deletes_original_occurrences() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert_openapi(&req);
				assert!(req.path.starts_with("/playlists/p/relationships/items?"));
				assert!(!req.path.contains("include="));
				match (n, req.method.as_str()) {
					(0, "GET") => MockResponse::json(
						200,
						r#"{"data":[
						{"id":"2","type":"tracks","meta":{"itemId":"a"}},
						{"id":"9","type":"videos","meta":{"itemId":"video"}}],
						"links":{"meta":{"nextCursor":"next"}}}"#,
					),
					(1, "GET") => {
						assert!(req.path.contains("page%5Bcursor%5D=next"));
						MockResponse::json(
							200,
							r#"{"data":[
							{"id":"2","type":"tracks","meta":{"itemId":"b"}}]}"#,
						)
					}
					(2 | 3, "POST") => {
						let body: Value = serde_json::from_str(&req.body).expect("added");
						let count = if n == 2 { 50 } else { 1 };
						let data = vec![json!({"type":"tracks","id":"2"}); count];
						assert_eq!(body, json!({"data":data,"meta":{"onDuplicates":"ADD"}}));
						MockResponse::json(200, json!({"data":data}).to_string())
					}
					(4, "DELETE") => {
						let body: Value = serde_json::from_str(&req.body).expect("removed");
						assert_eq!(
							body,
							json!({"data":[
							{"type":"tracks","id":"2","meta":{"itemId":"a"}},
							{"type":"tracks","id":"2","meta":{"itemId":"b"}}]})
						);
						MockResponse::json(200, r#"{"links":{"self":"/playlists/p"}}"#)
					}
					_ => panic!("unexpected request"),
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		api.replace_playlist_tracks("p", &["2"; 51])
			.await
			.expect("replacement");
		assert_eq!(calls.load(Ordering::SeqCst), 5);
	}

	#[tokio::test]
	async fn removal_targets_the_requested_duplicate_without_counting_videos() {
		let writes = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&writes);
		let server = MockServer::start(move |req: MockRequest| {
			let observed = Arc::clone(&observed);
			async move {
				if req.method == "GET" {
					return MockResponse::json(
						200,
						r#"{"data":[
						{"type":"tracks","id":"1","meta":{"itemId":"first"}},
						{"type":"videos","id":"7","meta":{"itemId":"video"}},
						{"type":"tracks","id":"1","meta":{"itemId":"second"}}]}"#,
					);
				}
				observed.fetch_add(1, Ordering::SeqCst);
				assert_eq!(req.method, "DELETE");
				let data: Value = serde_json::from_str(&req.body).expect("occurrence");
				assert_eq!(
					data,
					json!({"data":[{"type":"tracks","id":"1",
					"meta":{"itemId":"second"}}]})
				);
				MockResponse::json(204, "")
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		api.remove_playlist_tracks("p", &[1, 1])
			.await
			.expect("removed one copy");
		assert!(api.remove_playlist_tracks("p", &[0, 2]).await.is_err());
		assert_eq!(writes.load(Ordering::SeqCst), 1);
	}

	#[tokio::test]
	async fn visible_removal_skips_blocked_tracks_and_videos_in_one_snapshot() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert_openapi(&req);
				assert!(req.path.starts_with("/playlists/p/relationships/items?"));
				if call == 0 {
					assert_eq!(req.method, "GET");
					assert!(req.path.contains("include=items%2Citems.artists"));
					assert!(req.path.contains("replaceMedia=items"));
					let mut page: Value =
						serde_json::from_str(&playlist_page(false)).expect("page");
					page["links"] = json!({});
					for (i, id) in ["blocked", "video", "visible"].iter().enumerate() {
						page["data"][i]["meta"] = json!({"itemId":id});
					}
					page["data"][2]["meta"]["replacement"] = json!({
						"status":"REPLACED", "original":{"type":"tracks","id":"42"}
					});
					return MockResponse::json(200, page.to_string());
				}
				assert_eq!(req.method, "DELETE");
				let body: Value = serde_json::from_str(&req.body).expect("selected occurrence");
				assert_eq!(
					body,
					json!({"data":[{"type":"tracks","id":"42",
					"meta":{"itemId":"visible"}}]})
				);
				MockResponse::json(200, r#"{"links":{}}"#)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		api.remove_visible_playlist_tracks("p", &[0], |track| track.id != 2)
			.await
			.expect("visible index");
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn invalid_snapshots_and_partial_additions_leave_original_entries_intact() {
		let writes = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&writes);
		let server = MockServer::start(move |req: MockRequest| {
			let observed = Arc::clone(&observed);
			async move {
				if req.method == "GET" {
					let body = if req.path.starts_with("/playlists/missing/") {
						r#"{"data":[{"type":"tracks","id":"1"}]}"#
					} else if req.path.starts_with("/playlists/repeated/") {
						r#"{"data":[{"type":"tracks","id":"1","meta":{"itemId":"a"}},
							{"type":"tracks","id":"1","meta":{"itemId":"a"}}]}"#
					} else if req.path.starts_with("/playlists/partial/") {
						r#"{"data":[],"meta":{"total":2}}"#
					} else {
						r#"{"data":[{"type":"tracks","id":"1","meta":{"itemId":"a"}}]}"#
					};
					return MockResponse::json(200, body);
				}
				observed.fetch_add(1, Ordering::SeqCst);
				assert_eq!(req.method, "POST");
				if req.path.starts_with("/playlists/error/") {
					return MockResponse::json(503, "{}");
				}
				MockResponse::json(
					200,
					r#"{"data":[{"type":"tracks","id":"1"}],
					"meta":{"skipped":[{"id":"2","type":"tracks","reason":"NOT_FOUND"}]}}"#,
				)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		for id in ["missing", "repeated", "partial", "skipped", "error"] {
			assert!(api.replace_playlist_tracks(id, &["1", "2"]).await.is_err());
		}
		assert_eq!(writes.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn empty_playlist_without_linkage_does_not_fetch_items() {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/playlists/empty?"));
			MockResponse::json(
				200,
				r#"{"data":{"id":"empty",
				"attributes":{"name":"No tracks","numberOfItems":0}}}"#,
			)
		})
		.await;
		let api = browsing_api(&server, "US");
		let detail = api
			.get_openapi_playlist_detail("empty")
			.await
			.expect("empty playlist");
		assert!(detail.track_ids.is_empty());
		assert_eq!(detail.song_count, 0);
	}

	#[test]
	fn invalid_next_link_is_an_error() {
		let links = Links {
			meta: None,
			next: Some("/items?page=2".into()),
		};
		assert!(matches!(links.cursor(), Err(TidalError::Unexpected(_))));
	}
}
