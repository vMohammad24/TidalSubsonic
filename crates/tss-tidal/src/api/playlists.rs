use super::album_tracks::{TrackSource, shared_track, valid_track};
use super::catalog::{BATCH_SIZE, catalog_filter};
use super::miss_gate::MissKey;
use super::openapi::{
	Document, Index, Link, Replacement, Resource, TRACK_DETAILS, TRACK_INCLUDE, prefixed,
};
use super::pagination::{Pager, page};
use super::{
	CollectionPage, TRACK_CACHE, TidalApi, USER_MIXES_CACHE, best_artwork_url_owned,
	encode_path_segment, playlist_public,
};
use crate::error::TidalError;
use crate::models::{
	MixEndpointResponse, MixGains, MixIncluded, MixPlaylistAttrs, MixPlaylistInfo,
	MixPlaylistResource, Playlist, PlaylistAttributesV2, PlaylistDetail, PlaylistDetailIncluded,
	PlaylistItem, PlaylistItemKind as ItemKind, PlaylistItems as Items, PlaylistLinks as Links,
	SearchResultItems, Track,
};
use crate::session::{ApiVersion, PageKey};
use crate::stack_buf::{IntBuf, StackStr};
use bytes::Bytes;
use futures_util::TryFutureExt;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use reqwest::Method;
use serde::{Deserialize, Serialize, Serializer, de::IgnoredAny};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MIX_CONCURRENCY: usize = 8;
const MAX_MIX_ORDER_BYTES: usize = 32 * 1024;
const MIX_TRACK_BATCHES: usize = 100_usize.div_ceil(BATCH_SIZE);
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

#[derive(Deserialize, Serialize)]
struct MixEntry {
	#[serde(rename = "type")]
	kind: MixEntryKind,
	item: MixTrack,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum MixEntryKind {
	Track,
	Video,
}

#[derive(Deserialize, Serialize)]
struct MixTrack {
	id: i64,
	duration: i64,
	#[serde(rename = "replayGain")]
	replay_gain: Option<f64>,
	peak: Option<f64>,
}

enum MixSource {
	Saved(String, BulkMix),
	Live(BulkMix),
}

#[derive(Deserialize, Serialize)]
struct BulkMix {
	#[serde(skip)]
	body: Bytes,
	#[serde(default)]
	gains_checked: bool,
	items: Vec<MixEntry>,
	tracks: i32,
	seconds: i64,
}

impl BulkMix {
	fn totals(items: &[MixEntry]) -> Option<(i32, i64)> {
		if items.len() > 100 {
			return None;
		}
		items
			.iter()
			.filter(|row| matches!(row.kind, MixEntryKind::Track))
			.try_fold((0, 0i64), |(n, seconds), row| {
				(row.item.id > 0 && row.item.duration > 0).then_some(())?;
				Some((n + 1, seconds.checked_add(row.item.duration)?))
			})
	}

	fn matches(&self, count: Option<i32>, tracks: Option<i32>, duration: Option<&str>) -> bool {
		self.tracks > 0
			&& self.items.len() == self.tracks as usize
			&& count.is_none_or(|n| n == self.tracks)
			&& tracks.is_none_or(|n| n == self.tracks)
			&& duration.is_none_or(|value| TidalApi::playlist_duration(value) == Some(self.seconds))
	}

	fn complete(
		&self,
		first: &mut Items,
		attrs: &PlaylistAttributesV2,
		gains: &mut MixGains,
	) -> Result<bool, TidalError> {
		let Some(prefix) = first.data.as_mut() else {
			return Ok(false);
		};
		let mut buf = IntBuf::new();
		if !self.matches(
			attrs.number_of_items,
			attrs.number_of_track_items,
			attrs.duration.as_deref(),
		) || prefix.is_empty()
			|| prefix.len() > self.items.len()
			|| prefix.iter().zip(&self.items).any(|(link, row)| {
				!matches!(link.kind, ItemKind::Track) || link.id != buf.format_i64(row.item.id)
			}) {
			return Ok(false);
		}
		if prefix.len() == self.items.len() {
			if first.links.as_ref().is_some_and(|links| {
				links.next.as_ref().is_some_and(|s| !s.is_empty())
					|| links
						.meta
						.as_ref()
						.and_then(|m| m.next_cursor.as_ref())
						.is_some_and(|s| !s.is_empty())
			}) {
				return Ok(false);
			}
		} else if first
			.links
			.take()
			.map(Links::cursor)
			.transpose()?
			.flatten()
			.is_none()
		{
			return Ok(false);
		}
		gains.extend(self.items.iter().filter_map(|row| {
			let track = &row.item;
			((track.replay_gain.is_some() || track.peak.is_some())
				&& (track.replay_gain, track.peak) != (Some(0.0), Some(0.0)))
				.then_some((track.id, (track.replay_gain, track.peak)))
		}));
		prefix.extend(
			self.items
				.iter()
				.skip(prefix.len())
				.map(|row| PlaylistItem {
					id: row.item.id.to_string(),
					kind: ItemKind::Track,
				}),
		);
		Ok(true)
	}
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

#[derive(Default)]
struct PlaylistChanges {
	remove: Vec<Occurrence>,
	keep: Vec<String>,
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

fn mix_track_ready(id: i64) -> bool {
	TRACK_CACHE.get(&id).is_some_and(|track| {
		track.audio_quality.is_some()
			&& track.disc_number.is_some_and(|disc| disc > 0)
			&& track.track_number > 0
			&& !track.artists.is_empty()
			&& track
				.album
				.artists
				.as_ref()
				.is_some_and(|artists| !artists.is_empty())
	})
}

#[derive(Default)]
struct MixRows {
	body: OnceLock<Bytes>,
	rows: OnceLock<HashMap<i64, Bytes>>,
}

impl MixRows {
	fn track(&self, public: &Track) -> Option<(Track, &[u8])> {
		#[derive(Deserialize)]
		struct Page<'a> {
			#[serde(borrow)]
			items: Vec<Row<'a>>,
		}

		#[derive(Deserialize)]
		struct Row<'a> {
			#[serde(borrow)]
			item: &'a serde_json::value::RawValue,
		}

		let body = self.body.get()?;
		let rows = self.rows.get_or_init(|| {
			let Ok(page) = serde_json::from_slice::<Page<'_>>(body) else {
				return HashMap::new();
			};
			page.items
				.into_iter()
				.filter_map(|row| {
					let data = row.item.get().as_bytes();
					let item = serde_json::from_slice::<MixTrack>(data).ok()?;
					Some((item.id, body.slice_ref(data)))
				})
				.collect()
		});
		let row = rows.get(&public.id)?;
		let track: Track = serde_json::from_slice(row).ok()?;
		(track.id == public.id
			&& track.album.id == public.album.id
			&& track.duration == public.duration
			&& track.track_number == public.track_number
			&& track.volume_number == public.volume_number
			&& track
				.audio_quality
				.as_deref()
				.is_some_and(|quality| !quality.is_empty())
			&& valid_track(&track))
		.then_some((track, row))
	}
}

struct MixBatches<'a> {
	rows: &'a MixRows,
	order: Option<MixSource>,
	sender: mpsc::Sender<Vec<i64>>,
	seen: HashSet<i64>,
}

impl MixBatches<'_> {
	async fn links(&mut self, links: &[PlaylistItem]) {
		self.queue(
			links
				.iter()
				.filter(|link| matches!(link.kind, ItemKind::Track))
				.filter_map(|link| link.id.parse::<i64>().ok()),
		)
		.await;
	}

	async fn queue(&mut self, ids: impl Iterator<Item = i64>) {
		let mut batch = Vec::new();
		for id in ids {
			if id <= 0 || !self.seen.insert(id) || mix_track_ready(id) {
				continue;
			}
			if batch.is_empty() {
				batch.reserve_exact(BATCH_SIZE);
			}
			batch.push(id);
			if batch.len() == BATCH_SIZE {
				let _ = self.sender.send(std::mem::take(&mut batch)).await;
			}
		}
		if !batch.is_empty() {
			let _ = self.sender.send(batch).await;
		}
	}
}

impl TidalApi {
	async fn walk_playlist_tracks(
		&self,
		path: &str,
		first: Option<Items>,
		max_continuations: usize,
		lengths: Option<&HashMap<String, i64>>,
		mut batches: Option<&mut MixBatches<'_>>,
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
			if let Some(batches) = batches.as_deref_mut() {
				batches.links(&items).await;
			}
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
					&attrs,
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
		attrs: &MixPlaylistAttrs,
		first: Option<Items>,
		lengths: Option<&HashMap<String, i64>>,
	) -> Result<(i32, i64), TidalError> {
		if first.as_ref().is_none_or(|p| p.data.is_none())
			&& let Some(page) = self.bulk_mix(id).await?
		{
			if page.matches(
				attrs.number_of_items,
				attrs.number_of_track_items,
				attrs.duration.as_deref(),
			) {
				self.save_mix_order(id, attrs.last_modified_at.as_deref(), &page)
					.await;
			}
			return Ok((page.tracks, page.seconds));
		}
		let path = playlist_path(id, true)?;
		let mut tracks = 0i32;
		let mut seconds = 0i64;
		self.walk_playlist_tracks(
			path.as_str(),
			first,
			MAX_MIX_CONTINUATIONS,
			lengths,
			None,
			|_, length| {
				tracks = tracks.saturating_add(1);
				seconds = seconds.saturating_add(length);
			},
		)
		.await?;
		Ok((tracks, seconds))
	}

	async fn bulk_mix(&self, id: &str) -> Result<Option<BulkMix>, TidalError> {
		let mut path = StackStr::<96>::new();
		path.push_str("/mixes/");
		path.push_str(&encode_path_segment(id)?);
		path.push_str("/items");
		let (page, body, country) = match self
			.session
			.request_observed::<CollectionPage<MixEntry>, ()>(
				Method::GET,
				path.as_str(),
				Some(&[("limit", "100"), ("offset", "0")]),
				None,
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
			|| page.limit.is_some_and(|n| n < page.items.len() as i32)
			|| page.total_number_of_items != Some(page.items.len() as i32)
		{
			return Ok(None);
		}
		let totals = BulkMix::totals(&page.items);
		Ok(totals.map(|(tracks, seconds)| BulkMix {
			body: if country == self.session.country_code_arc() {
				body
			} else {
				Bytes::new()
			},
			gains_checked: page.items.iter().all(|row| {
				row.item.replay_gain.is_some() && row.item.peak.is_some_and(|peak| peak > 0.0)
			}),
			items: page.items,
			tracks,
			seconds,
		}))
	}

	async fn save_mix_order(&self, id: &str, revision: Option<&str>, page: &BulkMix) {
		if let Some(revision) = revision.filter(|s| !s.trim().is_empty())
			&& let Some((store, account, country)) = self.session.catalog_pages()
			&& let Ok(body) = serde_json::to_vec(&(revision, page))
			&& body.len() <= MAX_MIX_ORDER_BYTES
		{
			store.save(account, &country, PageKey::Mix(id), &body).await;
		}
	}

	async fn mix_source(&self, id: &str) -> Option<MixSource> {
		if let Some((store, account, country)) = self.session.catalog_pages()
			&& let Some(body) = store.load(account, &country, PageKey::Mix(id)).await
			&& body.len() <= MAX_MIX_ORDER_BYTES
			&& let Ok((revision, page)) = serde_json::from_slice::<(String, BulkMix)>(&body)
			&& !revision.trim().is_empty()
			&& BulkMix::totals(&page.items) == Some((page.tracks, page.seconds))
			&& page.matches(None, None, None)
		{
			return Some(MixSource::Saved(revision, page));
		}
		self.bulk_mix(id).await.ok().flatten().map(MixSource::Live)
	}

	pub async fn ensure_playlist_tracks(
		&self,
		ids: impl Iterator<Item = i64>,
	) -> Result<(), TidalError> {
		let missing: HashSet<_> = ids.filter(|id| !TRACK_CACHE.contains_key(id)).collect();
		if missing.len() > 1 {
			let rows = MixRows::default();
			stream::iter(missing.iter().copied())
				.chunks(BATCH_SIZE)
				.map(Ok)
				.try_for_each_concurrent(MIX_TRACK_BATCHES, |page| {
					self.prime_playlist_tracks(page, &rows)
				})
				.await?;
		}
		stream::iter(missing)
			.filter(|id| std::future::ready(!TRACK_CACHE.contains_key(id)))
			.map(Ok)
			.try_for_each_concurrent(MIX_CONCURRENCY, |id| self.get_track_arc(id).map_ok(drop))
			.await
	}

	async fn prime_playlist_tracks(
		&self,
		mut ids: Vec<i64>,
		rows: &MixRows,
	) -> Result<(), TidalError> {
		let mut gates = Vec::with_capacity(ids.len());
		let mut pending = Vec::new();
		while !ids.is_empty() {
			ids.retain(|&id| match MissKey::Entity("track", id).try_claim() {
				Ok(gate) if !mix_track_ready(id) => {
					gates.push(gate);
					true
				}
				Ok(_) => false,
				Err(wait) => {
					pending.push((id, wait));
					false
				}
			});
			self.fetch_mix_batch(&ids, rows).await?;
			gates.clear();
			ids.clear();
			for (id, wait) in pending.drain(..) {
				wait.await;
				if !mix_track_ready(id) {
					ids.push(id);
				}
			}
		}
		Ok(())
	}

	async fn mix_track_fallback(&self, public: &Track, rows: &MixRows) -> Option<Track> {
		let id = public.id;
		let row = rows.track(public);
		let Some((store, account, country)) = self.session.catalog_pages() else {
			return row.map(|(track, _)| track);
		};
		let mut path = StackStr::<32>::new();
		path.push_str("/tracks/");
		path.push_i64(id);
		let key = PageKey::catalog(ApiVersion::V1, path.as_str(), &[])?;
		if let Some((track, body)) = row {
			store.save(account, &country, key, body).await;
			return Some(track);
		}
		let body = store.load(account, &country, key).await?;
		let track: Track = serde_json::from_slice(&body).ok()?;
		(track.id == id && track.audio_quality.is_some()).then_some(track)
	}

	async fn fetch_mix_batch(&self, ids: &[i64], rows: &MixRows) -> Result<(), TidalError> {
		if ids.is_empty() {
			return Ok(());
		}
		let filter = catalog_filter(ids)?;
		let params = [
			("filter[id]", filter.as_str()),
			("include", TRACK_DETAILS),
			("includeLinkage", "credits.artist"),
		];
		let fields = if self.track_metadata.is_some() { 3 } else { 2 };
		let (doc, pending) = match self
			.session
			.catalog_get::<Document<Vec<Resource>>>(
				ApiVersion::OpenApi,
				"/tracks",
				&params[..fields],
			)
			.await
		{
			Ok(doc) => doc,
			Err(TidalError::ResourceNotFound(..) | TidalError::ApiError(405 | 410, _)) => {
				return Ok(());
			}
			Err(TidalError::ApiError(400 | 422, message))
				if message.contains("filter") || message.contains("include") =>
			{
				return Ok(());
			}
			Err(error) => return Err(error),
		};
		let index = Index::with_metadata(self, &doc.included);
		let mut decoded = 0u32;
		let complete = doc.data.len() == ids.len();
		for row in doc.data {
			if let Ok(id) = row.id.parse::<i64>()
				&& let Some(position) = ids.iter().position(|&wanted| wanted == id)
				&& let Some(mut track) = index.mix_track(row)
			{
				decoded |= 1 << position;
				if track.audio_quality.is_none() {
					let Some(fallback) = self.mix_track_fallback(&track, rows).await else {
						continue;
					};
					track = fallback;
				}
				if let Some(cached) = TRACK_CACHE.get(&track.id) {
					track.replay_gain = track.replay_gain.or(cached.replay_gain);
					track.peak = track.peak.or(cached.peak);
				}
				track.shrink_for_cache();
				TRACK_CACHE.insert(track.id, Arc::new(track));
			}
		}
		if complete
			&& decoded.count_ones() as usize == ids.len()
			&& let Some(pending) = pending
		{
			pending.save().await;
		}
		Ok(())
	}

	pub async fn mix_for_read(
		&self,
		playlist_id: &str,
		allows: impl Fn(i64) -> bool,
	) -> Result<PlaylistDetail, TidalError> {
		let rows = MixRows::default();
		let (sender, receiver) = mpsc::channel::<Vec<i64>>(MIX_TRACK_BATCHES);
		let detail = self
			.playlist_detail(
				playlist_id,
				Some(MixBatches {
					rows: &rows,
					order: None,
					sender,
					seen: HashSet::new(),
				}),
			)
			.map_ok(|(detail, order)| (detail, order, Instant::now()));
		let tracks = stream::unfold(receiver, |mut receiver| async move {
			receiver.recv().await.map(|ids| (Ok(ids), receiver))
		})
		.try_for_each_concurrent(MIX_TRACK_BATCHES, |mut ids| {
			ids.retain(|&id| allows(id));
			self.prime_playlist_tracks(ids, &rows)
		});
		let ((mut detail, order, ready), ()) = tokio::try_join!(detail, tracks)?;
		let (stored, order) = match order {
			Some(MixSource::Saved(_, page)) => (true, Some(page)),
			Some(MixSource::Live(page)) => (false, Some(page)),
			None => (false, None),
		};
		let wait = match &order {
			Some(page) if page.gains_checked => Duration::ZERO,
			Some(_) if detail.last_updated.is_some() && self.session.catalog_pages().is_some() => {
				Duration::from_secs(2)
			}
			_ => Duration::from_millis(350),
		};
		let complete = self
			.complete_mix_gains(&mut detail, wait.saturating_sub(ready.elapsed()))
			.await;
		if let Some(mut page) = order
			&& (!stored || (!page.gains_checked && complete))
		{
			for row in &mut page.items {
				if let Some(&pair) = detail.track_gains.get(&row.item.id) {
					(row.item.replay_gain, row.item.peak) = pair;
				}
			}
			page.gains_checked |= complete;
			self.save_mix_order(playlist_id, detail.last_updated.as_deref(), &page)
				.await;
		}
		Ok(detail)
	}

	pub async fn get_openapi_playlist_detail(
		&self,
		playlist_id: &str,
	) -> Result<PlaylistDetail, TidalError> {
		self.playlist_detail(playlist_id, None)
			.await
			.map(|(detail, _)| detail)
	}

	async fn mix_header(
		&self,
		id: &str,
		path: &str,
		batches: Option<&mut MixBatches<'_>>,
		gains: &mut MixGains,
	) -> Result<PlaylistDocument, TidalError> {
		let header = self
			.session
			.request::<PlaylistDocument>(
				Method::GET,
				path,
				Some(&[("include", "coverArt"), ("includeLinkage", "items")]),
				None,
				ApiVersion::OpenApi,
			)
			.and_then(|doc| async move {
				if doc.data.id != id.trim_matches(' ') {
					return Err(TidalError::Unexpected("Mismatched Tidal playlist".into()));
				}
				Ok(doc)
			});
		let (Some(user_id), Some(batches)) = (self.user_id(), batches) else {
			return header.await;
		};
		if let Some(mixes) = USER_MIXES_CACHE
			.get(&(user_id, self.session.country_code_arc()))
			.await && mixes
			.iter()
			.any(|mix| mix.id == id && mix.song_count > 0 && !(21..=100).contains(&mix.song_count))
		{
			return header.await;
		}
		let bulk = self.mix_source(id);
		tokio::pin!(header, bulk);
		let (mut doc, early) = tokio::select! {
			header = &mut header => (header?, None),
			page = &mut bulk => (header.await?, Some(page)),
		};
		if let Some(first) = doc
			.data
			.relationships
			.as_mut()
			.and_then(|r| r.items.as_mut())
			&& first.links.is_some()
			&& let Some(links) = first.data.as_deref().filter(|rows| !rows.is_empty())
		{
			batches.links(links).await;
			let source = match early {
				Some(result) => result,
				None => bulk.await,
			};
			let attrs = &doc.data.attributes;
			let revision = attrs.last_updated.as_deref();
			let live = match source {
				Some(MixSource::Saved(saved, page)) => {
					if revision == Some(saved.as_str()) && page.complete(first, attrs, gains)? {
						batches.order = Some(MixSource::Saved(saved, page));
						return Ok(doc);
					}
					self.bulk_mix(id).await.ok().flatten()
				}
				Some(MixSource::Live(page)) => Some(page),
				None => None,
			};
			if let Some(mut page) = live
				&& page.complete(first, attrs, gains)?
			{
				let _ = batches.rows.body.set(std::mem::take(&mut page.body));
				batches
					.queue(page.items.iter().map(|row| row.item.id))
					.await;
				batches.order = Some(MixSource::Live(page));
			}
		}
		Ok(doc)
	}

	async fn playlist_detail(
		&self,
		playlist_id: &str,
		mut batches: Option<MixBatches<'_>>,
	) -> Result<(PlaylistDetail, Option<MixSource>), TidalError> {
		let mut path = playlist_path(playlist_id, false)?;
		let mut track_gains = MixGains::new();
		let doc = self
			.mix_header(
				playlist_id,
				path.as_str(),
				batches.as_mut(),
				&mut track_gains,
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
				batches.as_mut(),
				|id, _| track_ids.push(id),
			)
			.await?;
		}
		Ok((
			PlaylistDetail {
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
				track_gains,
			},
			batches.and_then(|batches| batches.order),
		))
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

	async fn append_tracks<S: AsRef<str>>(
		&self,
		path: &str,
		ids: &[S],
		originals: &HashSet<&str>,
		added: &mut Vec<Occurrence>,
	) -> Result<(), TidalError> {
		if ids.iter().any(|id| id.as_ref().trim().is_empty()) {
			return Err(TidalError::Unexpected(
				"Empty Tidal playlist track id".into(),
			));
		}
		let mut requested = 0;
		for batch in ids.chunks(MUTATION_BATCH) {
			requested += batch.len();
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
			let skipped = result.meta.map_or(0, |meta| meta.skipped.len());
			let count = result.data.len();
			let mut pending = batch.iter();
			let mut matched = true;
			for entry in result.data {
				if entry.kind != "tracks" || !pending.any(|id| id.as_ref() == entry.id) {
					matched = false;
					continue;
				}
				let Some(item_id) = entry
					.meta
					.item_id
					.filter(|id| !id.is_empty() && id.len() <= 36)
				else {
					continue;
				};
				if originals.contains(item_id.as_str()) {
					matched = false;
					continue;
				}
				added.push(Occurrence {
					r#type: "tracks",
					id: entry.id,
					meta: OccurrenceMeta { item_id },
				});
			}
			if !matched || count + skipped != batch.len() {
				return Err(TidalError::Unexpected(
					"Incomplete Tidal playlist addition".into(),
				));
			}
			if skipped > 0 {
				if added.len() + skipped == requested {
					return Err(TidalError::ApiError(400, "Invalid song ID".into()));
				}
				return Err(TidalError::Unexpected(
					"Missing Tidal playlist addition receipts".into(),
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
		self.edit_playlist_tracks(playlist_id, Some(&[]), track_ids, ALL_TRACKS)
			.await
	}

	async fn playlist_occurrences(
		&self,
		path: &str,
		indices: Option<&[u32]>,
		allows: Option<impl Fn(&Track) -> bool>,
	) -> Result<PlaylistChanges, TidalError> {
		let mut changes = PlaylistChanges::default();
		let mut positions = indices.map(|ids| ids.iter().copied().collect::<HashSet<_>>());
		let mut visible = 0u32;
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
					changes.keep.push(item_id);
					return Ok(());
				}
				let selected = positions.as_mut().is_none_or(|ids| ids.remove(&visible));
				visible += 1;
				if !selected {
					changes.keep.push(item_id);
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
				changes.remove.push(Occurrence {
					r#type: "tracks",
					id,
					meta: OccurrenceMeta { item_id },
				});
				Ok(())
			},
		)
		.await?;
		if positions.is_some_and(|ids| !ids.is_empty()) {
			return Err(TidalError::ApiError(400, "Invalid song index".into()));
		}
		Ok(changes)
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
		self.update_playlist_tracks(playlist_id, indices, &[], ALL_TRACKS)
			.await
	}

	pub async fn remove_visible_playlist_tracks(
		&self,
		playlist_id: &str,
		indices: &[u32],
		allows: impl Fn(&Track) -> bool,
	) -> Result<(), TidalError> {
		self.update_playlist_tracks(playlist_id, indices, &[], Some(allows))
			.await
	}

	pub async fn update_playlist_tracks(
		&self,
		playlist_id: &str,
		indices: &[u32],
		additions: &[String],
		allows: Option<impl Fn(&Track) -> bool>,
	) -> Result<(), TidalError> {
		self.edit_playlist_tracks(playlist_id, Some(indices), additions, allows)
			.await
	}

	pub async fn replace_playlist_tracks<S: AsRef<str>>(
		&self,
		playlist_id: &str,
		track_ids: &[S],
	) -> Result<(), TidalError> {
		self.edit_playlist_tracks(playlist_id, None, track_ids, ALL_TRACKS)
			.await
	}

	async fn edit_playlist_tracks<S: AsRef<str>>(
		&self,
		playlist_id: &str,
		indices: Option<&[u32]>,
		additions: &[S],
		allows: Option<impl Fn(&Track) -> bool>,
	) -> Result<(), TidalError> {
		let path = playlist_path(playlist_id, true)?;
		let path = path.as_str();
		let changes = if let Some([]) = indices {
			if additions.is_empty() {
				return Ok(());
			}
			PlaylistChanges::default()
		} else {
			self.playlist_occurrences(path, indices, allows).await?
		};
		let mut originals = HashSet::with_capacity(changes.remove.len() + changes.keep.len());
		if changes
			.remove
			.iter()
			.map(|entry| entry.meta.item_id.as_str())
			.chain(changes.keep.iter().map(String::as_str))
			.any(|item_id| !originals.insert(item_id))
		{
			return Err(TidalError::Unexpected(
				"Repeated Tidal playlist occurrence".into(),
			));
		}
		let mut added = Vec::with_capacity(additions.len());
		let mut result = self
			.append_tracks(path, additions, &originals, &mut added)
			.await;
		if added
			.iter()
			.any(|entry| !originals.insert(entry.meta.item_id.as_str()))
		{
			added.sort_unstable_by(|a, b| a.meta.item_id.cmp(&b.meta.item_id));
			added.dedup_by(|a, b| a.meta.item_id == b.meta.item_id);
			result = Err(TidalError::Unexpected(
				"Repeated Tidal playlist addition".into(),
			));
		}
		let result = match result {
			Ok(()) => self.delete_occurrences(path, &changes.remove).await,
			Err(error) => match self.delete_occurrences(path, &added).await {
				Ok(()) => Err(error),
				Err(failure) => {
					tracing::warn!(%failure, "Failed to roll back Tidal playlist additions");
					Err(TidalError::Unexpected(
						"Incomplete Tidal playlist rollback".into(),
					))
				}
			},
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

	#[derive(Default)]
	struct MixStore {
		order: std::sync::Mutex<Option<Vec<u8>>>,
		saves: AtomicUsize,
	}

	impl crate::session::CatalogPages for MixStore {
		fn load<'a>(
			&'a self,
			account: i64,
			country: &'a str,
			key: PageKey<'a>,
		) -> futures_util::future::BoxFuture<'a, Option<bytes::Bytes>> {
			Box::pin(async move {
				assert_eq!((account, country), (98850600, "US"));
				assert!(matches!(key, PageKey::Mix("m-saved")));
				self.order.lock().expect("order").clone().map(Into::into)
			})
		}

		fn save<'a>(
			&'a self,
			account: i64,
			country: &'a str,
			key: PageKey<'a>,
			body: &'a [u8],
		) -> futures_util::future::BoxFuture<'a, ()> {
			Box::pin(async move {
				assert_eq!((account, country), (98850600, "US"));
				assert!(matches!(key, PageKey::Mix("m-saved")));
				assert!(body.len() <= MAX_MIX_ORDER_BYTES);
				assert!(!String::from_utf8_lossy(body).contains("unrelated"));
				*self.order.lock().expect("order") = Some(body.to_vec());
				self.saves.fetch_add(1, Ordering::Relaxed);
			})
		}
	}

	#[tokio::test]
	async fn a_short_mix_reuses_verified_gains_without_waiting_for_unrelated_playlists() {
		use super::super::{LibraryHints, PRELOAD_CACHE};

		let calls = Arc::new(AtomicUsize::new(0));
		let bulk = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let body = if req.path.starts_with("/playlists/m-saved?") {
				json!({"data":{"id":"m-saved","attributes":{
					"name":"Mix","lastModifiedAt":"2026-12-28T00:00:00Z","numberOfItems":2},
					"relationships":{"items":{"data":[{"type":"tracks","id":"9876011"},
						{"type":"tracks","id":"9876012"}],"links":{}}}}})
			} else {
				assert!(req.path.starts_with("/mixes/m-saved/items?"));
				bulk.fetch_add(1, Ordering::Relaxed);
				let items = [9876011, 9876012].map(
					|id| json!({"type":"track","item":{"id":id,"duration":30,"replayGain":0,"peak":0}}),
				);
				json!({"offset":0,"limit":100,"totalNumberOfItems":2,"items":items})
			};
			async move { MockResponse::json(200, body.to_string()) }
		})
		.await;
		let store = Arc::new(MixStore::default());
		let mut api = browsing_api(&server, "US");
		let mut session = Arc::into_inner(api.session).expect("session");
		session.user_id = Some(98850600);
		api.session = Arc::new(session.with_catalog_pages(store.clone()));
		let key = (98850600, api.catalog_country());
		let (sender, receiver) = tokio::sync::watch::channel(Arc::default());
		PRELOAD_CACHE.insert(key.clone(), receiver);
		sender
			.send(Arc::new(LibraryHints {
				complete: true,
				gains: MixGains::from([(9876011, (Some(-3.0), Some(0.7)))]),
				..Default::default()
			}))
			.expect("active preload");
		let first = api
			.mix_for_read("m-saved", |_| false)
			.await
			.expect("initial mix");
		let (_pending, receiver) = tokio::sync::watch::channel(Arc::default());
		PRELOAD_CACHE.insert(key.clone(), receiver);
		let second = tokio::time::timeout(
			Duration::from_secs(1),
			api.mix_for_read("m-saved", |_| false),
		)
		.await
		.expect("saved mix did not wait for preload")
		.expect("stored mix");
		PRELOAD_CACHE.invalidate(&key);
		assert_eq!(first.track_gains[&9876011], (Some(-3.0), Some(0.7)));
		assert_eq!(first.track_gains, second.track_gains);
		assert_eq!(calls.load(Ordering::Relaxed), 1);
		assert_eq!(store.saves.load(Ordering::Relaxed), 1);
	}

	#[tokio::test]
	async fn mix_reads_reuse_only_verified_order_across_sessions() {
		let phase = Arc::new(AtomicUsize::new(0));
		let active = Arc::clone(&phase);
		let bulk = Arc::new(AtomicUsize::new(0));
		let calls = Arc::clone(&bulk);
		let server = MockServer::start(move |req: MockRequest| {
			let step = active.load(Ordering::Relaxed);
			let first = if step < 3 { 98850601 } else { 98850604 };
			let last = [98850602, 98850603, 98850603, 98850605, 98850606, 98850607][step];
			let revision = match step {
				0 => Some("2026-12-27T00:00:00Z"),
				5 => None,
				_ => Some("2026-12-28T00:00:00Z"),
			};
			let page = if req.path.starts_with("/userDailyMixes/me?") {
				json!({"included":[{"type":"playlists","id":"m-saved","attributes":{
					"name":"Feed name","lastModifiedAt":revision}}]})
			} else if req.path.starts_with("/playlists/m-saved?") {
				json!({"data":{"id":"m-saved","attributes":{
					"name":format!("Fresh {step}"),"lastModifiedAt":revision},
					"relationships":{"items":{"data":[{"type":"tracks","id":first.to_string()}],
					"links":{"meta":{"nextCursor":"next"}}}}}})
			} else {
				assert!(
					req.path.starts_with("/mixes/m-saved/items?"),
					"{}",
					req.path
				);
				calls.fetch_add(1, Ordering::Relaxed);
				let items = [first, last, first].map(|id| {
					json!({"type":"track","item":{
					"id":id,"duration":30,"replayGain":-4.5,"peak":0.9,"title":"unrelated"}})
				});
				json!({"offset":0,"limit":100,"totalNumberOfItems":3,"items":items})
			};
			async move { MockResponse::json(200, page.to_string()) }
		})
		.await;
		let store = Arc::new(MixStore::default());
		let connect = || {
			let mut api = browsing_api(&server, "US");
			let mut session = Arc::into_inner(api.session).expect("session");
			session.user_id = Some(98850600);
			api.session = Arc::new(session.with_catalog_pages(store.clone()));
			api
		};
		let mixes = connect()
			.fetch_mix_endpoint("/userDailyMixes/me", &[])
			.await
			.expect("feed");
		assert_eq!((mixes[0].song_count, mixes[0].duration_secs), (3, 90));
		assert_eq!(store.saves.load(Ordering::Relaxed), 1);
		for (step, (tail, requests, saves)) in [
			(98850602, 1, 1),
			(98850603, 2, 2),
			(98850603, 2, 2),
			(98850605, 3, 3),
			(98850606, 4, 4),
			(98850607, 5, 4),
		]
		.into_iter()
		.enumerate()
		{
			if step == 4 {
				let mut body = store.order.lock().expect("order");
				let mut doc: Value =
					serde_json::from_slice(body.as_deref().expect("saved")).expect("JSON");
				doc[1]["items"][1]["item"]["id"] = json!(0);
				*body = Some(serde_json::to_vec(&doc).expect("invalid order"));
			}
			phase.store(step, Ordering::Relaxed);
			let first = if step < 3 { 98850601 } else { 98850604 };
			let detail = connect()
				.mix_for_read("m-saved", |id| {
					assert!(
						id == first || id == tail,
						"stale prefetch {id} in step {step}"
					);
					false
				})
				.await
				.expect("mix");
			assert_eq!(
				detail.track_ids,
				[first.to_string(), tail.to_string(), first.to_string()]
			);
			assert_eq!(detail.name, format!("Fresh {step}"));
			assert_eq!(detail.track_gains[&tail], (Some(-4.5), Some(0.9)));
			assert_eq!(bulk.load(Ordering::Relaxed), requests);
			assert_eq!(store.saves.load(Ordering::Relaxed), saves);
		}
	}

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
			.mix_totals(
				"a",
				&serde_json::from_str("{}").expect("attributes"),
				None,
				Some(&HashMap::new()),
			)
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

	fn mix_track_document(ids: &[i64]) -> Value {
		let mut page = crate::api::relations::fixtures::tracks(98847900, ids);
		let Value::Array(resources) = page["included"].take() else {
			panic!("expected resources");
		};
		let mut rows = Vec::new();
		let mut included = Vec::new();
		for mut row in resources {
			if row["type"] == "tracks" {
				row["attributes"]["createdAt"] = json!("2026-01-01T00:00:00Z");
				rows.push(row);
			} else {
				if row["type"] == "credits" {
					row["relationships"] = json!({"artist":{"data":{"type":"artists","id":"55"}}});
				}
				included.push(row);
			}
		}
		json!({"data":rows,"included":included})
	}

	#[tokio::test]
	async fn a_mix_recovers_missing_quality_from_the_same_verified_track() {
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			seen.fetch_add(1, Ordering::Relaxed);
			async move {
				let page = if req.path.starts_with("/playlists/m-quality?") {
					json!({"data":{"id":"m-quality","attributes":{
						"name":"Mix","numberOfItems":2,"duration":"PT2M"},
						"relationships":{"items":{"data":[{"type":"tracks","id":"98853301"}],
						"links":{"meta":{"nextCursor":"next"}}}}}})
				} else if req.path.starts_with("/mixes/m-quality/items?") {
					let mut row = crate::api::relations::fixtures::v1_tracks(
						98847900,
						0,
						100,
						1,
						&[98853302],
					)["items"][0]
						.take();
					row["duration"] = json!(60);
					row["trackNumber"] = json!(1);
					row["audioQuality"] = json!("HIGH");
					row["replayGain"] = json!(-7.5);
					row["peak"] = json!(0.8);
					json!({"offset":0,"limit":100,"totalNumberOfItems":2,"items":[
						{"type":"track","item":{"id":98853301,"duration":60}},
						{"type":"track","item":row}]})
				} else {
					assert!(req.path.starts_with("/tracks?"));
					if req.path.contains("98853301") {
						mix_track_document(&[98853301])
					} else {
						let mut page = mix_track_document(&[98853302]);
						page["data"][0]["attributes"]["mediaTags"] = json!([]);
						page
					}
				};
				MockResponse::json(200, page.to_string())
			}
		})
		.await;
		let mut api = browsing_api(&server, "US");
		Arc::get_mut(&mut api.session)
			.expect("exclusive session")
			.user_id = Some(98853300);
		let detail = api.mix_for_read("m-quality", |_| true).await.expect("mix");
		assert_eq!(detail.track_ids, ["98853301", "98853302"]);
		assert_eq!(
			detail.track_gains.get(&98853302),
			Some(&(Some(-7.5), Some(0.8)))
		);
		let track = api.get_track_arc(98853302).await.expect("existing track");
		assert_eq!(track.audio_quality.as_deref(), Some("HIGH"));
		assert_eq!(track.replay_gain, Some(-7.5));
		assert_eq!(calls.load(Ordering::Relaxed), 4);
	}

	#[test]
	fn a_mix_rejects_incomplete_and_mismatched_track_rows() {
		let mut source = crate::api::relations::fixtures::v1_tracks(74, 0, 1, 1, &[111]);
		let mut row = source["items"][0].take();
		let public: Track = serde_json::from_value(row.clone()).expect("fixture");
		row["audioQuality"] = json!("LOSSLESS");
		let rows_for = |row| {
			let rows = MixRows::default();
			let data = json!({"items":[{"type":"track","item":row}]}).to_string();
			rows.body.set(Bytes::from(data)).expect("first page");
			rows
		};
		let rows = rows_for(row.clone());
		let (track, body) = rows.track(&public).expect("matching track");
		assert_eq!(track.audio_quality.as_deref(), Some("LOSSLESS"));
		assert!(
			rows.body
				.get()
				.expect("raw page")
				.as_ptr_range()
				.contains(&body.as_ptr())
		);
		for (field, value) in [
			("id", json!(112)),
			("duration", json!(87)),
			("album", json!({"id":75,"title":"Other"})),
			("audioQuality", json!("")),
			("trackNumber", json!(2)),
			("volumeNumber", json!(2)),
			("title", json!("")),
		] {
			let mut invalid = row.clone();
			invalid[field] = value;
			assert!(rows_for(invalid).track(&public).is_none(), "{field}");
		}
	}

	#[tokio::test]
	async fn mix_reads_overlap_pagination_and_preserve_order_and_metadata() {
		static READS: AtomicUsize = AtomicUsize::new(0);
		fn receive(_: &TidalApi, _: i64, read: &dyn Fn() -> Option<crate::api::catalog::Metadata>) {
			let fields = read().expect("complete metadata");
			assert_eq!(fields.credits[0].artist_id.as_deref(), Some("55"));
			assert_eq!(fields.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
			READS.fetch_add(1, Ordering::Relaxed);
		}
		let overlap = Arc::new(tokio::sync::Barrier::new(2));
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let barrier = Arc::clone(&overlap);
			seen.fetch_add(1, Ordering::Relaxed);
			async move {
				assert_openapi(&req);
				assert!(!req.path.contains("replaceMedia"));
				if req.path.starts_with("/playlists/m-batch?") {
					assert!(req.path.contains("include=coverArt"));
					assert!(req.path.contains("includeLinkage=items"));
					return MockResponse::json(
						200,
						r#"{
						"data":{"id":"m-batch","attributes":{"name":"Generated",
						"createdAt":"2026-01-10T00:00:00Z","lastModifiedAt":"2026-01-12T00:00:00Z",
						"accessType":"PRIVATE","duration":"PT6M"},
						"relationships":{"items":{"data":[
							{"type":"tracks","id":"98847901"},{"type":"videos","id":"9"},
							{"type":"tracks","id":"98847902"},{"type":"tracks","id":"98847901"},
							{"type":"tracks","id":"98847903"}],
							"links":{"meta":{"nextCursor":"n+1"}}}}},
						"included":[{"type":"artworks","id":"art","attributes":{
						"files":[{"href":"https://example.com/mix","meta":{"width":320,"height":320}}]}}]
					}"#,
					);
				}
				if req
					.path
					.starts_with("/playlists/m-batch/relationships/items?")
				{
					assert!(req.path.contains("page%5Bcursor%5D=n%2B1"));
					barrier.wait().await;
					return MockResponse::json(
						200,
						r#"{"data":[
						{"type":"tracks","id":"98847904"},{"type":"tracks","id":"98847901"}]}"#,
					);
				}
				assert!(req.path.starts_with("/tracks?"));
				assert!(req.path.contains("include=artists.profileArt"));
				assert!(req.path.contains("albums.artists.profileArt"));
				assert!(req.path.contains("albums.coverArt"));
				assert!(req.path.contains("includeLinkage=credits.artist"));
				let document = if req.path.contains("filter%5Bid%5D=98847901%2C98847903&") {
					barrier.wait().await;
					mix_track_document(&[98847901, 98847903, 98847909])
				} else {
					assert!(
						req.path.contains("filter%5Bid%5D=98847904&"),
						"{}",
						req.path
					);
					mix_track_document(&[98847904])
				};
				MockResponse::json(200, document.to_string())
			}
		})
		.await;
		let mut api = browsing_api(&server, "US");
		api.track_metadata = Some(receive);
		let detail = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			api.mix_for_read("m-batch", |id| id != 98847902),
		)
		.await
		.expect("concurrent reads")
		.expect("mix");
		assert_eq!(
			detail.track_ids,
			[
				"98847901", "98847902", "98847901", "98847903", "98847904", "98847901"
			]
		);
		assert_eq!(detail.cover_art.as_deref(), Some("https://example.com/mix"));
		assert_eq!(detail.created.as_deref(), Some("2026-01-10T00:00:00Z"));
		assert_eq!(detail.last_updated.as_deref(), Some("2026-01-12T00:00:00Z"));
		assert_eq!(detail.public_playlist, Some(false));
		assert_eq!(detail.duration_secs, 360);
		assert_eq!(READS.load(Ordering::Relaxed), 3);
		for id in [98847901, 98847903, 98847904] {
			let track = api.get_track_arc(id).await.expect("preloaded track");
			assert_eq!(track.id, id);
			assert_eq!(track.album.title, "LP");
			assert_eq!(track.audio_quality.as_deref(), Some("HI_RES_LOSSLESS"));
		}
		assert!(!TRACK_CACHE.contains_key(&98847902));
		assert!(!TRACK_CACHE.contains_key(&98847909));
		assert_eq!(calls.load(Ordering::Relaxed), 4);
	}

	#[tokio::test]
	async fn playlist_validation_batches_unique_misses_and_rejects_unresolved_tracks() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::Relaxed);
			async move {
				if call == 0 {
					assert!(req.path.starts_with("/tracks?"));
					assert!(req.path.contains("99800811"));
					assert_eq!(req.path.matches("99800812").count(), 1);
					return MockResponse::json(
						200,
						mix_track_document(&[99800811, 99800812]).to_string(),
					);
				}
				assert!(req.path.starts_with("/tracks/99800813?"));
				MockResponse::json(404, "{}")
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		for _ in 0..2 {
			api.ensure_playlist_tracks([99800811, 99800812, 99800812].into_iter())
				.await
				.expect("valid playlist");
		}
		assert!(
			api.ensure_playlist_tracks([99800811, 99800813].into_iter())
				.await
				.is_err()
		);
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn mix_reads_recheck_shared_upgrades_and_retry_only_sparse_tracks() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let id = 98849150 + observed.fetch_add(1, Ordering::Relaxed) as i64;
			async move {
				assert!(req.path.contains(&format!("filter%5Bid%5D={id}&")));
				MockResponse::json(200, mix_track_document(&[id]).to_string())
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let ids = [98849150, 98849151];
		let owners = ids.map(|id| {
			Track {
				id,
				..Default::default()
			}
			.cache_owned();
			let Ok(owner) = MissKey::Entity("track", id).try_claim() else {
				panic!("expected initial owner");
			};
			owner
		});
		let rows = MixRows::default();
		let refresh = api.prime_playlist_tracks(ids.to_vec(), &rows);
		tokio::pin!(refresh);
		tokio::select! {
			biased;
			_ = &mut refresh => panic!("read used a sparse cache entry"),
			_ = tokio::task::yield_now() => {}
		}
		api.fetch_mix_batch(&ids[..1], &rows)
			.await
			.expect("shared upgrade");
		drop(owners);
		refresh.await.expect("shared lookup");
		assert!(ids.into_iter().all(mix_track_ready));
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn mix_reads_propagate_terminal_batch_errors_and_allow_unsupported_filters() {
		for status in [403, 429, 503, 405, 422] {
			let server = MockServer::start(move |req: MockRequest| async move {
				if req.path.starts_with("/playlists/m-errors?") {
					return MockResponse::json(
						200,
						r#"{"data":{"id":"m-errors","attributes":{"name":"Mix"},
						"relationships":{"items":{"data":[{"type":"tracks","id":"98849152"}]}}}}"#,
					);
				}
				assert!(req.path.starts_with("/tracks?"));
				MockResponse::json(status, r#"{"error":"unsupported filter"}"#)
					.with_header("Retry-After", "120")
			})
			.await;
			let api = browsing_api(&server, "US");
			api.session
				.options
				.write()
				.expect("session")
				.max_http_retries = Some(0);
			let result = api.mix_for_read("m-errors", |_| true).await;
			assert!(matches!(
				(status, result),
				(403, Err(TidalError::ApiError(403, _)))
					| (429, Err(TidalError::RateLimitAfter(120)))
					| (503, Err(TidalError::ApiError(503, _)))
					| (405 | 422, Ok(_))
			));
		}
	}

	#[tokio::test]
	async fn mix_reads_reject_mismatched_headers_before_reading_items() {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/playlists/expected?"));
			MockResponse::json(
				200,
				r#"{"data":{"id":"other","attributes":{"name":"Mix"}}}"#,
			)
		})
		.await;
		let api = browsing_api(&server, "US");
		assert!(matches!(api.mix_for_read("expected", |_| true).await,
			Err(TidalError::Unexpected(message)) if message == "Mismatched Tidal playlist"));
	}

	#[tokio::test]
	async fn mix_reads_use_one_verified_bulk_page_and_five_full_detail_batches_for_99_tracks() {
		let overlap = Arc::new(tokio::sync::Barrier::new(2));
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let barrier = Arc::clone(&overlap);
			seen.fetch_add(1, Ordering::Relaxed);
			async move {
				let page = if req.path.starts_with("/playlists/m-long?") {
					barrier.wait().await;
					let links = (98849000..98849020)
						.map(|id| json!({"type":"tracks","id":id.to_string()}))
						.collect::<Vec<_>>();
					json!({"data":{"id":"m-long","attributes":{"name":"Long mix"},
						"relationships":{"items":{"data":links,"links":{"meta":{"nextCursor":"a"}}}}}})
				} else if req.path.starts_with("/mixes/m-long/items?") {
					barrier.wait().await;
					assert!(req.path.contains("limit=100&offset=0"));
					let rows = (98849000..98849099)
						.map(|id| {
							json!({"type":"track","item":{"id":id,"duration":60,
							"replayGain":-4.5,"peak":0.95}})
						})
						.collect::<Vec<_>>();
					json!({"offset":0,"limit":100,"totalNumberOfItems":99,"items":rows})
				} else {
					assert!(req.path.starts_with("/tracks?"), "{}", req.path);
					let ids = req
						.path
						.split_once("filter%5Bid%5D=")
						.expect("filter")
						.1
						.split('&')
						.next()
						.expect("ids")
						.split("%2C")
						.map(|id| id.parse::<i64>().expect("track id"))
						.collect::<Vec<_>>();
					assert!(ids.len() <= 20);
					if ids.contains(&98849000) {
						Track {
							id: 98849001,
							replay_gain: Some(-1.5),
							..Default::default()
						}
						.cache_owned();
					}
					mix_track_document(&ids)
				};
				MockResponse::json(200, page.to_string())
			}
		})
		.await;
		let mut api = browsing_api(&server, "US");
		Arc::get_mut(&mut api.session).expect("session").user_id = Some(98849000);
		Track {
			id: 98849000,
			title: "Sparse".into(),
			audio_quality: Some("HIGH".into()),
			peak: Some(0.85),
			..Default::default()
		}
		.cache_owned();
		let detail = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			api.mix_for_read("m-long", |_| true),
		)
		.await
		.expect("overlapping bulk page")
		.expect("mix");
		assert!(
			detail
				.track_ids
				.iter()
				.map(String::as_str)
				.eq((98849000..98849099).map(|id| id.to_string()))
		);
		assert!((98849000..98849099).all(mix_track_ready));
		assert_eq!(detail.track_gains.len(), 99);
		assert_eq!(detail.track_gains[&98849098], (Some(-4.5), Some(0.95)));
		let first = api.get_track_arc(98849000).await.expect("cached");
		assert_eq!(first.peak, Some(0.85));
		assert_eq!(first.audio_quality.as_deref(), Some("HI_RES_LOSSLESS"));
		assert_eq!(first.artists[0].name, "Artist");
		let second = api.get_track_arc(98849001).await.expect("racing preload");
		assert_eq!(second.replay_gain, Some(-1.5));
		assert_eq!(second.album.title, "LP");
		assert_eq!(calls.load(Ordering::Relaxed), 7);
	}

	#[tokio::test]
	async fn mix_reads_reject_replacements_and_incomplete_or_stale_bulk_pages() {
		for (first, total, duration, kind, next, count) in [
			(99, 2, 60, "track", true, 2),
			(1, 3, 60, "track", true, 2),
			(1, 2, 59, "track", true, 2),
			(1, 2, 60, "video", true, 2),
			(1, 2, 60, "track", false, 2),
			(1, 2, 60, "track", true, 3),
		] {
			let server = MockServer::start(move |req: MockRequest| async move {
				let page = if req.path.starts_with("/playlists/m-stale?") {
					let links = next.then(|| json!({"meta":{"nextCursor":"more"}}));
					json!({"data":{"id":"m-stale","attributes":{"name":"Mix","duration":"PT2M","numberOfTrackItems":count},
						"relationships":{"items":{"data":[{"type":"tracks","id":"1"}],"links":links}}}})
				} else if req.path.starts_with("/mixes/m-stale/items?") {
					json!({"offset":0,"limit":100,"totalNumberOfItems":total,"items":[
						{"type":"track","item":{"id":first,"duration":60,"replayGain":-2.0}},
						{"type":kind,"item":{"id":3,"duration":duration}}]})
				} else {
					assert!(
						req.path
							.starts_with("/playlists/m-stale/relationships/items?")
					);
					assert!(req.path.contains("page%5Bcursor%5D=more"));
					json!({"data":[{"type":"tracks","id":"2"}]})
				};
				MockResponse::json(200, page.to_string())
			})
			.await;
			let mut api = browsing_api(&server, "US");
			Arc::get_mut(&mut api.session).expect("session").user_id = Some(98849100);
			let detail = api
				.mix_for_read("m-stale", |id| {
					assert!(id == 1 || (id == 2 && next));
					false
				})
				.await
				.expect("mix");
			assert!(detail.track_gains.is_empty());
			if next {
				assert_eq!(detail.track_ids, ["1", "2"]);
			} else {
				assert_eq!(detail.track_ids, ["1"]);
			}
		}
	}

	#[tokio::test]
	async fn mix_reads_retry_only_missing_or_incomplete_tracks_by_original_id() {
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			seen.fetch_add(1, Ordering::Relaxed);
			async move {
				if req.path.starts_with("/playlists/m-fallback?") {
					return MockResponse::json(
						200,
						r#"{"data":{"id":"m-fallback",
						"attributes":{"name":"Mix"},"relationships":{"items":{"data":[
						{"type":"tracks","id":"98848001"},{"type":"tracks","id":"98848002"},
						{"type":"tracks","id":"98848003"}]}}}}"#,
					);
				}
				let document = if req.path.starts_with("/tracks?") {
					assert!(
						req.path
							.contains("filter%5Bid%5D=98848001%2C98848002%2C98848003")
					);
					let mut doc = mix_track_document(&[98848001, 98848002]);
					doc["data"][0]["attributes"]["mediaTags"] = json!([]);
					doc
				} else {
					let id = if req.path.starts_with("/tracks/98848002?") {
						98848002
					} else {
						assert!(req.path.starts_with("/tracks/98848003?"));
						98848003
					};
					let mut doc = mix_track_document(&[id]);
					doc["data"] = doc["data"][0].take();
					doc
				};
				MockResponse::json(200, document.to_string())
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let detail = api.mix_for_read("m-fallback", |_| true).await.expect("mix");
		assert_eq!(detail.track_ids, ["98848001", "98848002", "98848003"]);
		assert!(TRACK_CACHE.contains_key(&98848001));
		assert!(!TRACK_CACHE.contains_key(&98848002));
		assert!(!TRACK_CACHE.contains_key(&98848003));
		for id in [98848001, 98848002, 98848003] {
			assert_eq!(api.get_track_arc(id).await.expect("track").id, id);
		}
		assert_eq!(calls.load(Ordering::Relaxed), 4);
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
	async fn combined_edits_validate_visible_indices_before_appending_and_remove_originals_last() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				match (call, req.method.as_str()) {
					(0 | 1, "GET") => {
						let mut page: Value =
							serde_json::from_str(&playlist_page(false)).expect("page");
						page["links"] = json!({});
						for (i, id) in ["hidden", "video", "old"].iter().enumerate() {
							page["data"][i]["meta"] = json!({"itemId":id});
						}
						MockResponse::json(200, page.to_string())
					}
					(2, "POST") => MockResponse::json(
						200,
						r#"{"data":[
						{"id":"1","type":"tracks","meta":{"itemId":"new"}}]}"#,
					),
					(3, "DELETE") => {
						let body: Value = serde_json::from_str(&req.body).expect("removed");
						assert_eq!(
							body,
							json!({"data":[{"id":"1","type":"tracks","meta":{"itemId":"old"}}]})
						);
						MockResponse::json(204, "")
					}
					_ => panic!("unexpected playlist request"),
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let visible = Some(|track: &Track| track.id != 2);
		let additions = [String::from("1")];
		assert!(matches!(
			api.update_playlist_tracks("p", &[0, 1], &additions, visible).await,
			Err(TidalError::ApiError(400, message)) if message == "Invalid song index"
		));
		api.update_playlist_tracks("p", &[0, 0], &additions, visible)
			.await
			.expect("edited");
		assert_eq!(calls.load(Ordering::SeqCst), 4);
	}

	#[tokio::test]
	async fn skipped_songs_only_roll_back_new_occurrences_and_require_confirmed_cleanup() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				match req.method.as_str() {
					"GET" => MockResponse::json(
						200,
						r#"{"data":[
						{"id":"1","type":"tracks","meta":{"itemId":"old"}}]}"#,
					),
					"POST" => {
						let item = if req.path.starts_with("/playlists/reused/") {
							"old"
						} else {
							"new"
						};
						MockResponse::json(
							200,
							json!({
								"data":[{"id":"1","type":"tracks","meta":{"itemId":item}}],
								"meta":{"skipped":[{"id":"9","type":"tracks","reason":"NOT_FOUND"}]}
							})
							.to_string(),
						)
					}
					"DELETE" => {
						assert!(matches!(call, 2 | 5));
						let body: Value = serde_json::from_str(&req.body).expect("rollback");
						assert_eq!(
							body,
							json!({"data":[{"id":"1","type":"tracks","meta":{"itemId":"new"}}]})
						);
						if req.path.starts_with("/playlists/failure/") {
							return MockResponse::json(503, "{}");
						}
						MockResponse::json(204, "")
					}
					_ => panic!("unexpected playlist request"),
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let additions = [String::from("9"), String::from("1")];
		assert!(matches!(
			api.update_playlist_tracks("p", &[0], &additions, ALL_TRACKS).await,
			Err(TidalError::ApiError(400, message)) if message == "Invalid song ID"
		));
		for id in ["failure", "reused"] {
			assert!(matches!(
				api.replace_playlist_tracks(id, &additions).await,
				Err(TidalError::Unexpected(_))
			));
		}
		assert_eq!(calls.load(Ordering::SeqCst), 8);
	}

	#[tokio::test]
	async fn a_later_batch_failure_rolls_back_all_confirmed_playlist_additions() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				let entries = (0..MUTATION_BATCH)
					.map(|i| {
						json!({
							"id":"1","type":"tracks","meta":{"itemId":format!("added-{i:02}")}
						})
					})
					.collect::<Vec<_>>();
				match (call, req.method.as_str()) {
					(0, "POST") => MockResponse::json(200, json!({"data":entries}).to_string()),
					(1, "POST") => MockResponse::json(503, "{}"),
					(2, "DELETE") => {
						let body: Value = serde_json::from_str(&req.body).expect("rollback");
						assert_eq!(body, json!({"data":entries}));
						MockResponse::json(204, "")
					}
					_ => panic!("unexpected playlist request"),
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		assert!(
			api.add_tracks_to_playlist("p", &["1"; MUTATION_BATCH + 1])
				.await
				.is_err()
		);
		assert_eq!(calls.load(Ordering::SeqCst), 3);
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
