use super::album_tracks::{TrackSource, shared_track};
use super::openapi::{
	ALBUM_INCLUDE, ARTIST_INCLUDE, Document, Index, Link, TRACK_INCLUDE, prefixed,
};
use super::pagination::Pager;
use super::{
	Album, Artist, CollectionPage, SearchResultItems, StackStr, TidalApi, TidalError, Track,
};
use crate::models::RecommendationItem;
use crate::session::ApiVersion;
use crate::stack_buf::IntBuf;
use serde::de::DeserializeOwned;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

const INLINE_TRACK_LIMIT: u32 = super::OPENAPI_PAGE_SIZE * 2;
const RELEASE_PAGE_SIZE: u32 = 500;
const MAX_RELEASE_PAGES: usize = 512;
const MAX_RELEASES: usize = RELEASE_PAGE_SIZE as usize * MAX_RELEASE_PAGES;

static ITEMS: LazyLock<String> = LazyLock::new(|| prefixed("items", TRACK_INCLUDE));
static RELEASES: LazyLock<String> = LazyLock::new(|| prefixed("albums", ALBUM_INCLUDE));
static TOP: LazyLock<String> = LazyLock::new(|| prefixed("tracks", TRACK_INCLUDE));
static SIMILAR_ARTISTS: LazyLock<String> =
	LazyLock::new(|| prefixed("similarArtists", ARTIST_INCLUDE));
static SIMILAR_TRACKS: LazyLock<String> =
	LazyLock::new(|| prefixed("similarTracks", TRACK_INCLUDE));

#[derive(Clone, Copy)]
enum Relation {
	Items,
	Releases(Option<bool>),
	Top,
	SimilarArtists,
	SimilarTracks,
}

impl Relation {
	fn endpoint(self) -> (&'static str, &'static str, &'static str, &'static str) {
		match self {
			Self::Items => ("/albums/", "items", "tracks", &ITEMS),
			Self::Releases(_) => ("/artists/", "albums", "albums", &RELEASES),
			Self::Top => ("/artists/", "tracks", "tracks", &TOP),
			Self::SimilarArtists => ("/artists/", "similarArtists", "artists", &SIMILAR_ARTISTS),
			Self::SimilarTracks => ("/tracks/", "similarTracks", "tracks", &SIMILAR_TRACKS),
		}
	}
}

fn incomplete() -> TidalError {
	TidalError::Unexpected("Incomplete Tidal relationship".into())
}

impl TidalApi {
	async fn relation<T>(
		&self,
		relation: Relation,
		id: i64,
		limit: u32,
		offset: u32,
		decode: impl Fn(&Index<'_>, &Link) -> Option<T>,
		accept: impl Fn(&T) -> bool,
	) -> Result<SearchResultItems<T>, TidalError> {
		let limit = i32::try_from(limit).map_err(|_| incomplete())?;
		let offset = i32::try_from(offset).map_err(|_| incomplete())?;
		let (prefix, name, expected, include) = relation.endpoint();
		let mut path = StackStr::<80>::new();
		path.push_str(prefix);
		path.push_i64(id);
		path.push_str("/relationships/");
		path.push_str(name);
		let linkage = match relation {
			Relation::Top => "tracks.credits.artist",
			Relation::Items => "items.credits.artist",
			Relation::SimilarTracks => "similarTracks.credits.artist",
			_ => "",
		};
		let mut params = [
			("include", include),
			("collapseBy", "FINGERPRINT"),
			("includeLinkage", linkage),
			("", ""),
		];
		let mut count = if matches!(relation, Relation::Top) {
			2
		} else {
			1
		};
		if self.track_metadata.is_some() && !linkage.is_empty() {
			params[count] = params[2];
			count += 1;
		}
		let mut pager = Pager::default();
		let mut items = Vec::new();
		let mut total = None;
		let mut raw = 0usize;
		let mut matched = 0usize;
		let mut release_ids = HashSet::new();
		let filter_releases = matches!(relation, Relation::Releases(_));
		loop {
			let mut query = params;
			let mut len = count;
			if let Some(cursor) = pager.cursor() {
				query[len] = ("page[cursor]", cursor);
				len += 1;
			}
			let (doc, pending) = self
				.session
				.catalog_get::<Document<Vec<Link>>>(
					ApiVersion::OpenApi,
					path.as_str(),
					&query[..len],
				)
				.await?;
			if let Some(count) = doc.meta.total {
				if count < 0 || total.is_some_and(|n| n != count) {
					return Err(incomplete());
				}
				total = Some(count);
			}
			let next = pager.checked_next(doc.links)?;
			let more = next.is_some();
			raw += doc.data.len();
			if (more && doc.data.is_empty())
				|| total.is_some_and(|n| raw > n as usize || (!more && raw != n as usize))
			{
				return Err(incomplete());
			}
			let mut index = None;
			for link in &doc.data {
				if matches!(relation, Relation::Items) && link.kind == "videos" {
					continue;
				}
				if link.kind != expected {
					return Err(incomplete());
				}
				if matches!(relation, Relation::Releases(None))
					&& !release_ids.insert(link.id.parse::<i64>().map_err(|_| incomplete())?)
				{
					return Err(TidalError::Unexpected(
						"Overlapping artist release pages".into(),
					));
				}
				let wanted = matched >= offset as usize && items.len() < limit as usize;
				if wanted || filter_releases {
					let resources =
						index.get_or_insert_with(|| Index::with_metadata(self, &doc.included));
					if filter_releases
						&& !resources
							.streamable("albums", &link.id)
							.ok_or_else(incomplete)?
					{
						continue;
					}
					let item = decode(resources, link).ok_or_else(incomplete)?;
					if !accept(&item) {
						continue;
					}
					if wanted {
						items.push(item);
					}
				}
				matched += 1;
			}
			if let Some(pending) = pending
				&& items.len() == raw
			{
				pending.save().await;
			}
			if !pager.set_next(next) || items.len() == limit as usize {
				let count = if !more {
					Some(i32::try_from(matched).map_err(|_| incomplete())?)
				} else if matches!(relation, Relation::Items) || filter_releases {
					None
				} else {
					total
				};
				return Ok(SearchResultItems {
					items,
					limit: Some(limit),
					offset: Some(offset),
					total_number_of_items: count,
				});
			}
		}
	}

	async fn album_tracks_page<T>(
		&self,
		album_id: i64,
		limit: u32,
		offset: u32,
		prefer_bulk: bool,
		map: impl Fn(Track) -> T,
		preview: impl Fn(Option<&[T]>),
	) -> Result<SearchResultItems<T>, TidalError> {
		let end = offset.saturating_add(limit);
		if limit > 0 && end > super::OPENAPI_PAGE_SIZE {
			let expected = super::ALBUM_CACHE
				.get(&album_id)
				.and_then(|album| album.number_of_tracks);
			if prefer_bulk
				|| offset >= super::OPENAPI_PAGE_SIZE
				|| (end > INLINE_TRACK_LIMIT
					&& expected.is_some_and(|n| n > INLINE_TRACK_LIMIT as i32))
			{
				let page = self
					.v1_ordered_tracks(TrackSource::Album(album_id), limit, offset, expected, &map)
					.await?;
				let count = if prefer_bulk {
					preview(page.as_ref().map(|page| page.items.as_slice()));
					self.get_album_arc(album_id).await?.number_of_tracks
				} else {
					None
				};
				if let Some(page) = page
					&& count.is_none_or(|n| page.total_number_of_items == Some(n))
				{
					return Ok(page);
				}
			}
		}
		self.relation(
			Relation::Items,
			album_id,
			limit,
			offset,
			|index, link| {
				index
					.track_on_album(
						&link.id,
						album_id,
						link.meta.track_number,
						link.meta.volume_number,
					)
					.map(&map)
			},
			|_| true,
		)
		.await
	}

	pub async fn get_album_tracks(
		&self,
		album_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Track>, TidalError> {
		let mut page = self
			.album_tracks_page(
				album_id,
				limit,
				offset,
				false,
				std::convert::identity,
				|_| {},
			)
			.await?;
		if page.total_number_of_items.is_none() {
			page.total_number_of_items = page
				.items
				.first()
				.and_then(|track| track.album.number_of_tracks);
		}
		Ok(page)
	}

	pub(super) async fn fetch_album_tracks(
		&self,
		album_id: i64,
		prefer_bulk: bool,
		preview: impl Fn(Option<&[Arc<Track>]>),
	) -> Result<Vec<Arc<Track>>, TidalError> {
		let page = self
			.album_tracks_page(album_id, 10_000, 0, prefer_bulk, shared_track, preview)
			.await?;
		if page.total_number_of_items != Some(page.items.len() as i32) {
			return Err(incomplete());
		}
		Ok(page.items)
	}

	async fn v1_page<T: DeserializeOwned>(
		&self,
		relation: Relation,
		id: i64,
		limit: u32,
		offset: u32,
		item_id: impl Fn(&T) -> i64,
	) -> Result<Option<SearchResultItems<T>>, TidalError> {
		let (prefix, suffix) = match relation {
			Relation::Releases(Some(_)) => ("/artists/", "/albums"),
			Relation::Top => ("/artists/", "/toptracks"),
			Relation::SimilarTracks => ("/tracks/", "/recommendations"),
			_ => return Ok(None),
		};
		let mut path = StackStr::<64>::new();
		path.push_str(prefix);
		path.push_i64(id);
		path.push_str(suffix);
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		let params = [
			("limit", limit_buf.format_u32(limit)),
			("offset", offset_buf.format_u32(offset)),
			("filter", "EPSANDSINGLES"),
		];
		let count = if matches!(relation, Relation::Releases(Some(true))) {
			3
		} else {
			2
		};
		let (page, pending) = match self
			.session
			.catalog_get::<CollectionPage<T>>(ApiVersion::V1, path.as_str(), &params[..count])
			.await
		{
			Ok(page) => page,
			Err(TidalError::ResourceNotFound(..) | TidalError::ApiError(405 | 410, _)) => {
				return Ok(None);
			}
			Err(TidalError::ApiError(400 | 422, message))
				if ["filter", "limit", "offset", "unsupported"]
					.iter()
					.any(|key| message.contains(key)) =>
			{
				return Ok(None);
			}
			Err(TidalError::Parse(error)) if error.is_data() => return Ok(None),
			Err(error) => return Err(error),
		};
		let received = page.items.len();
		if page.offset.is_some_and(|n| u32::try_from(n) != Ok(offset))
			|| page
				.limit
				.is_some_and(|n| n < 0 || received > n as usize || (n == 0 && limit > 0))
			|| received > limit as usize
			|| page.items.iter().any(|item| item_id(item) <= 0)
			|| page.total_number_of_items.is_some_and(|total| {
				total < 0
					|| (limit > 0 && received == 0 && offset < total as u32)
					|| (received > 0 && offset.saturating_add(received as u32) > total as u32)
			}) {
			return Err(incomplete());
		}
		if let Some(pending) = pending
			&& offset == 0
			&& (page.total_number_of_items == Some(received as i32)
				|| (!matches!(relation, Relation::Releases(_)) && received == limit as usize))
		{
			pending.save().await;
		}
		Ok(Some(page.into()))
	}

	async fn v1_releases(
		&self,
		artist_id: i64,
		singles: bool,
	) -> Result<Option<Vec<Album>>, TidalError> {
		let mut releases = Vec::new();
		let mut total = None;
		let mut seen = HashSet::new();
		for _ in 0..MAX_RELEASE_PAGES {
			let offset = releases.len();
			let Some(page) = self
				.v1_page(
					Relation::Releases(Some(singles)),
					artist_id,
					RELEASE_PAGE_SIZE,
					offset as u32,
					|album: &Album| album.id,
				)
				.await?
			else {
				return if offset == 0 {
					Ok(None)
				} else {
					Err(incomplete())
				};
			};
			let received = page.items.len();
			if let Some(count) = page.total_number_of_items {
				let count = count as usize;
				if count > MAX_RELEASES || total.is_some_and(|previous| previous != count) {
					return Err(incomplete());
				}
				total = Some(count);
			}
			let next = offset + received;
			if total.is_some_and(|n| next > n || (received == 0 && next < n)) {
				return Err(incomplete());
			}
			let limit = page
				.limit
				.map_or(RELEASE_PAGE_SIZE as usize, |n| n as usize);
			let finished = total.map_or(received < limit, |n| next == n);
			if (!finished || offset > 0) && page.items.iter().any(|album| !seen.insert(album.id)) {
				return Err(incomplete());
			}
			if offset == 0 {
				releases = page.items;
			} else {
				releases.extend(page.items);
			}
			if finished {
				return Ok(Some(releases));
			}
		}
		Err(incomplete())
	}

	pub async fn get_all_artist_releases(&self, artist_id: i64) -> Result<Vec<Album>, TidalError> {
		let (albums, singles) = tokio::try_join!(
			self.v1_releases(artist_id, false),
			self.v1_releases(artist_id, true),
		)?;
		if let (Some(mut albums), Some(singles)) = (albums, singles) {
			if albums.len() + singles.len() > MAX_RELEASES {
				return Err(incomplete());
			}
			if albums.is_empty() {
				return Ok(singles);
			}
			albums.extend(singles);
			return Ok(albums);
		}
		let page = self
			.artist_releases(artist_id, MAX_RELEASES as u32, 0, None)
			.await?;
		if page.total_number_of_items != Some(page.items.len() as i32) {
			return Err(incomplete());
		}
		Ok(page.items)
	}

	pub async fn get_artist_albums(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Album>, TidalError> {
		self.artist_releases(artist_id, limit, offset, Some(false))
			.await
	}

	pub async fn get_artist_singles(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Album>, TidalError> {
		self.artist_releases(artist_id, limit, offset, Some(true))
			.await
	}

	async fn artist_releases(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
		singles: Option<bool>,
	) -> Result<SearchResultItems<Album>, TidalError> {
		if let Some(single) = singles
			&& let Some(page) = self
				.v1_page(
					Relation::Releases(Some(single)),
					artist_id,
					limit,
					offset,
					|album: &Album| album.id,
				)
				.await?
		{
			return Ok(page);
		}
		self.relation(
			Relation::Releases(singles),
			artist_id,
			limit,
			offset,
			|index, link| index.album(&link.id),
			|album| {
				singles.is_none_or(|single| {
					single == matches!(album.album_type.as_deref(), Some("EP" | "SINGLE"))
				})
			},
		)
		.await
	}

	fn prefer_bulk_tracks(&self, limit: u32, offset: u32) -> bool {
		let window = if offset == 0 && self.track_metadata.is_some() {
			INLINE_TRACK_LIMIT
		} else {
			super::OPENAPI_PAGE_SIZE
		};
		offset.saturating_add(limit) > window
	}

	pub async fn get_artist_top_tracks(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Track>, TidalError> {
		if self.prefer_bulk_tracks(limit, offset)
			&& let Some(page) = self
				.v1_page(Relation::Top, artist_id, limit, offset, |item: &Track| {
					item.id
				})
				.await?
		{
			return Ok(page);
		}
		self.relation(
			Relation::Top,
			artist_id,
			limit,
			offset,
			|index, link| index.track(&link.id),
			|_| true,
		)
		.await
	}

	pub async fn get_similar_artists(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Artist>, TidalError> {
		self.relation(
			Relation::SimilarArtists,
			artist_id,
			limit,
			offset,
			|index, link| index.linked_artist(&link.id, true),
			|_| true,
		)
		.await
	}

	pub async fn get_track_recommendations(
		&self,
		track_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<RecommendationItem>, TidalError> {
		if self.prefer_bulk_tracks(limit, offset)
			&& let Some(page) = self
				.v1_page(
					Relation::SimilarTracks,
					track_id,
					limit,
					offset,
					|item: &RecommendationItem| item.track.id,
				)
				.await?
		{
			return Ok(page);
		}
		self.relation(
			Relation::SimilarTracks,
			track_id,
			limit,
			offset,
			|index, link| {
				index
					.track(&link.id)
					.map(|track| RecommendationItem { track })
			},
			|_| true,
		)
		.await
	}
}

#[cfg(test)]
pub(super) mod fixtures {
	use serde_json::{Value, json};

	pub(in crate::api) fn releases(kinds: &[&str]) -> Value {
		let mut included =
			vec![json!({"type":"artists","id":"8847","attributes":{"name":"Artist"}})];
		let data = kinds
			.iter()
			.enumerate()
			.map(|(position, kind)| {
				let id = (981040 + position).to_string();
				included.push(json!({"type":"albums","id":id,"attributes":{
				"albumType":kind, "title":"Release", "numberOfTrackItems":2, "duration":"PT2M",
				"availability":["STREAM"]
			},"relationships":{"artists":{"data":[{"type":"artists","id":"8847"}]}}}));
				json!({"type":"albums","id":id})
			})
			.collect::<Vec<_>>();
		json!({"data":data,"included":included})
	}

	pub(in crate::api) fn v1_tracks(
		album: i64,
		offset: u32,
		limit: u32,
		total: u32,
		ids: &[i64],
	) -> Value {
		let items: Vec<_> = ids
			.iter()
			.map(|id| {
				json!({
					"id": id, "title": "Track", "duration": 86, "explicit": false,
					"trackNumber": 3, "volumeNumber": 1,
					"artist": {"id": 10, "name": "Artist"},
					"artists": [{"id": 10, "name": "Artist"}],
					"album": {"id": album, "title": "Record"}
				})
			})
			.collect();
		json!({"offset":offset,"limit":limit,"totalNumberOfItems":total,"items":items})
	}

	pub(in crate::api) fn tracks(album: i64, ids: &[i64]) -> Value {
		let album = album.to_string();
		let artists = json!({"data":[{"type":"artists","id":"8847"}]});
		let mut included = vec![
			json!({"type":"artists","id":"8847","attributes":{"name":"Artist"}}),
			json!({"type":"credits","id":"C1","attributes":{"name":"Writer","role":"Composer"}}),
			json!({"type":"albums","id":album,"attributes":{"title":"LP","duration":"PT2M","albumType":"ALBUM"},
				"relationships":{"artists":artists}}),
		];
		let data = ids
			.iter()
			.enumerate()
			.map(|(position, id)| {
				let id = id.to_string();
				let meta = json!({"trackNumber":position+1,"volumeNumber":1});
				included.push(json!({"type":"tracks","id":id,"attributes":{
				"title":"Track","duration":"PT1M","explicit":false,"mediaTags":["HIRES_LOSSLESS"]
			},"relationships":{"albums":{"data":[{"type":"albums","id":album,"meta":meta}]},
				"artists":artists,"credits":{"data":[{"type":"credits","id":"C1"}]}}}));
				json!({"type":"tracks","id":id,"meta":meta})
			})
			.collect::<Vec<_>>();
		included.reverse();
		json!({"data":data,"included":included})
	}
}

#[cfg(test)]
mod tests {
	use super::fixtures::{releases, tracks, v1_tracks};
	use super::*;
	use crate::api::tests::browsing_api;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use crate::session::{CatalogPages, PageKey};
	use bytes::Bytes;
	use futures_util::future::BoxFuture;
	use serde_json::json;
	use std::sync::atomic::{AtomicUsize, Ordering};

	#[derive(Default)]
	struct Ranking(std::sync::Mutex<Bytes>);

	impl CatalogPages for Ranking {
		fn load<'a>(&'a self, _: i64, _: &'a str, _: PageKey<'a>) -> BoxFuture<'a, Option<Bytes>> {
			Box::pin(async { Some(self.0.lock().expect("ranking").clone()) })
		}

		fn save<'a>(
			&'a self,
			_: i64,
			_: &'a str,
			_: PageKey<'a>,
			body: &'a [u8],
		) -> BoxFuture<'a, ()> {
			Box::pin(async move {
				*self.0.lock().expect("ranking") = Bytes::copy_from_slice(body);
			})
		}
	}

	#[tokio::test]
	async fn rankings_retry_incomplete_responses_and_only_save_verified_pages() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			let call = observed.fetch_add(1, Ordering::Relaxed);
			async move {
				let mut page = tracks(13, &[41]);
				match call {
					0 => page["meta"] = json!({"total": 2}),
					1 => page["included"] = json!([]),
					2 => page["data"]
						.as_array_mut()
						.expect("links")
						.push(json!({"type":"tracks", "id":"42"})),
					_ => {}
				}
				MockResponse::json(200, page.to_string())
			}
		})
		.await;
		let mut api = browsing_api(&server, "US");
		let pages = Arc::new(Ranking::default());
		let mut session = api
			.session
			.as_ref()
			.clone()
			.with_catalog_pages(pages.clone());
		session.user_id = Some(8839403);
		api.session = Arc::new(session);
		for _ in 0..2 {
			assert!(api.get_artist_top_tracks(10, 1, 0).await.is_err());
			assert!(pages.0.lock().expect("ranking").is_empty());
		}
		let seed = api.get_artist_top_tracks(10, 1, 0).await.expect("seed");
		assert_eq!(seed.items[0].id, 41);
		assert!(pages.0.lock().expect("ranking").is_empty());
		for _ in 0..2 {
			let page = api.get_artist_top_tracks(10, 20, 0).await.expect("top");
			assert_eq!(page.items[0].id, 41);
		}
		assert_eq!(calls.load(Ordering::Relaxed), 4);
	}

	#[tokio::test]
	async fn known_long_albums_use_a_single_ordered_bulk_request() -> Result<(), TidalError> {
		let album_id = 99165717;
		super::super::ALBUM_CACHE.insert(
			album_id,
			Arc::new(Album {
				id: album_id,
				number_of_tracks: Some(41),
				..Default::default()
			}),
		);
		let server = MockServer::start(move |req: MockRequest| async move {
			assert!(req.path.starts_with("/albums/99165717/tracks?"));
			assert!(req.path.ends_with("&limit=1000&offset=0"));
			let ids = (1..=41).rev().collect::<Vec<_>>();
			MockResponse::json(200, v1_tracks(album_id, 0, 1000, 41, &ids).to_string())
		})
		.await;
		let page = browsing_api(&server, "US")
			.fetch_album_tracks(album_id, false, |_| {})
			.await?;
		assert!(page.iter().map(|track| track.id).eq((1..=41).rev()));
		Ok(())
	}

	#[tokio::test]
	async fn unrelated_bulk_tracks_fall_back_to_the_requested_album() -> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::Relaxed);
			async move {
				if n == 0 {
					assert!(req.path.starts_with("/albums/99165718/tracks?"));
					assert!(req.path.ends_with("&limit=1&offset=20"));
					return MockResponse::json(200, v1_tracks(73, 20, 1, 21, &[99]).to_string());
				}
				assert!(
					req.path
						.starts_with("/albums/99165718/relationships/items?")
				);
				MockResponse::json(
					200,
					tracks(99165718, &(1..=21).collect::<Vec<_>>()).to_string(),
				)
			}
		})
		.await;
		let page = browsing_api(&server, "US")
			.get_album_tracks(99165718, 1, 20)
			.await?;
		assert_eq!(page.total_number_of_items, Some(21));
		assert!(page.items.iter().map(|track| track.id).eq([21]));
		assert_eq!(calls.load(Ordering::Relaxed), 2);
		Ok(())
	}

	#[tokio::test]
	async fn album_offsets_count_tracks_and_ignore_video_links() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/albums/13/relationships/items?"));
				let mut doc = if req.path.contains("page%5Bcursor%5D=last%2B") {
					let mut doc = tracks(13, &[14, 12]);
					doc["data"][0]["meta"] = json!({"trackNumber":1,"volumeNumber":2});
					doc
				} else {
					let mut doc = tracks(13, &[15, 11]);
					doc["data"]
						.as_array_mut()
						.expect("ordered links")
						.insert(1, json!({"type":"videos","id":"200"}));
					doc["links"] = json!({"meta":{"nextCursor":"last+"}});
					doc
				};
				doc["meta"] = json!({"total":5});
				MockResponse::json(200, doc.to_string())
			}
		})
		.await;
		let page = browsing_api(&server, "US")
			.get_album_tracks(13, 2, 1)
			.await
			.expect("mixed album");
		assert!(page.items.iter().map(|t| t.id).eq([11, 14]));
		assert_eq!(page.items[1].disc_number, Some(2));
		assert_eq!(
			(page.offset, page.limit, page.total_number_of_items),
			(Some(1), Some(2), Some(4))
		);
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn unavailable_editions_are_excluded_before_release_offsets() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.path.starts_with("/artists/123/albums?") {
				return MockResponse::json(405, "{}");
			}
			let mut page = releases(&["ALBUM", "SINGLE", "ALBUM", "EP"]);
			page["included"][1]["attributes"]["availability"] = json!([]);
			page["included"][2]["attributes"]
				.as_object_mut()
				.expect("attributes")
				.remove("availability");
			MockResponse::json(200, page.to_string())
		})
		.await;
		let api = browsing_api(&server, "US");
		let albums = api
			.get_all_artist_releases(123)
			.await
			.expect("playable releases");
		assert!(albums.iter().map(|a| a.id).eq([981042, 981043]));
		let singles = api.get_artist_singles(123, 1, 0).await.expect("singles");
		assert_eq!(singles.items[0].id, 981043);
	}

	#[tokio::test]
	async fn release_listing_rejects_overlaps_and_unfinished_pages() {
		for mode in ["overlap", "missing", "inconsistent", "complete"] {
			let server = MockServer::start(move |req: MockRequest| async move {
				if req.path.starts_with("/artists/123/albums?") {
					return MockResponse::json(405, "{}");
				}
				let last = req.path.contains("page%5Bcursor%5D=second");
				let mut doc = releases(&["ALBUM"]);
				doc["meta"] = json!({"total":2});
				if last {
					if mode != "overlap" {
						doc["data"][0]["id"] = json!("981041");
						doc["included"][1]["id"] = json!("981041");
					}
					match mode {
						"missing" => doc["data"] = json!([]),
						"inconsistent" => doc["meta"]["total"] = json!(3),
						_ => {}
					}
				} else {
					doc["links"] = json!({"meta":{"nextCursor":"second"}});
				}
				MockResponse::json(200, doc.to_string())
			})
			.await;
			let releases = browsing_api(&server, "US")
				.get_all_artist_releases(123)
				.await;
			if mode == "complete" {
				assert_eq!(releases.expect("complete release list").len(), 2);
			} else {
				assert!(releases.is_err(), "{mode}");
			}
		}
	}

	#[tokio::test]
	async fn release_type_filters_run_before_pagination_and_combined_load_visits_once() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let legacy = req.path.starts_with("/artists/123/albums?");
			if !legacy {
				observed.fetch_add(1, Ordering::SeqCst);
			}
			async move {
				if legacy {
					return MockResponse::json(405, "{}");
				}
				assert!(req.path.starts_with("/artists/123/relationships/albums?"));
				assert!(req.path.contains("albums.artists"));
				MockResponse::json(
					200,
					releases(&["EP", "ALBUM", "SINGLE", "ALBUM"]).to_string(),
				)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let combined = api.get_all_artist_releases(123).await.expect("all");
		assert_eq!(combined.len(), 4);
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		let albums = api.get_artist_albums(123, 1, 1).await.expect("albums");
		let singles = api.get_artist_singles(123, 1, 1).await.expect("singles");
		assert_eq!(
			(albums.items[0].id, albums.total_number_of_items),
			(981043, Some(2))
		);
		assert_eq!(
			(singles.items[0].id, singles.total_number_of_items),
			(981042, Some(2))
		);
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn top_tracks_and_similarity_stop_at_the_requested_window() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(!req.path.contains("cursor"));
				let mut doc = if req.path.starts_with("/artists/8/relationships/tracks?") {
					assert!(req.path.contains("collapseBy=FINGERPRINT"));
					tracks(13,&[1,2])
				} else if req.path.starts_with("/tracks/9/relationships/similarTracks?") {
					assert!(req.path.contains("similarTracks.credits"));
					tracks(13,&[2,1])
				} else {
					assert!(req.path.starts_with("/artists/8/relationships/similarArtists?"));
					assert!(req.path.contains("similarArtists.profileArt"));
					json!({"data":[{"type":"artists","id":"44"}],"included":[{"type":"artists","id":"44","attributes":{"name":"Similar"}}]})
				};
				doc["links"] = json!({"meta":{"nextCursor":"unused"}});
				doc["meta"] = json!({"total":20});
				MockResponse::json(200, doc.to_string())
			}
		}).await;
		let api = browsing_api(&server, "US");
		let top = api.get_artist_top_tracks(8, 1, 0).await.expect("top");
		let similar = api
			.get_track_recommendations(9, 1, 0)
			.await
			.expect("similar");
		let artists = api.get_similar_artists(8, 1, 0).await.expect("artists");
		assert_eq!(top.items[0].id, 1);
		assert_eq!(similar.items[0].track.id, 2);
		assert_eq!(artists.items[0].id, 44);
		assert_eq!(top.total_number_of_items, Some(20));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn v1_discography_fetches_both_feeds_in_parallel_and_uses_actual_offsets() {
		let barrier = Arc::new(tokio::sync::Barrier::new(2));
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			let barrier = Arc::clone(&barrier);
			async move {
				assert!(req.path.starts_with("/artists/10/albums?"));
				assert!(req.path.contains("limit=500"));
				let first = req.path.contains("offset=0");
				if first {
					barrier.wait().await;
				}
				let page = if req.path.contains("filter=EPSANDSINGLES") {
					assert!(first);
					json!({"offset":0,"totalNumberOfItems":1,"items":[{"id":3}]})
				} else if first {
					json!({"offset":0,"limit":1,"totalNumberOfItems":2,"items":[{"id":1}]})
				} else {
					assert!(req.path.contains("offset=1"));
					json!({"offset":1,"limit":1,"items":[{"id":2}]})
				};
				MockResponse::json(200, page.to_string())
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let albums = tokio::time::timeout(
			std::time::Duration::from_secs(3),
			api.get_all_artist_releases(10),
		)
		.await
		.expect("parallel feeds")
		.expect("all releases");
		assert!(albums.iter().map(|album| album.id).eq([1, 2, 3]));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn incomplete_v1_continuations_never_return_partial_releases() {
		for second in [
			r#"{"items":[]}"#,
			r#"{"items":[{"id":1}]}"#,
			r#"{"offset":0,"items":[{"id":2}]}"#,
			r#"{"totalNumberOfItems":3,"items":[{"id":2}]}"#,
			r#"{"items":[{"id":0}]}"#,
			r#"{"offset":1}"#,
		] {
			let server = MockServer::start(move |req: MockRequest| async move {
				assert!(req.path.starts_with("/artists/10/albums?"));
				let body = if req.path.contains("filter=EPSANDSINGLES") {
					r#"{"items":[]}"#
				} else if req.path.contains("offset=0") {
					r#"{"items":[{"id":1}],"totalNumberOfItems":2}"#
				} else {
					second
				};
				MockResponse::json(200, body)
			})
			.await;
			let api = browsing_api(&server, "US");
			assert!(
				matches!(
					api.get_all_artist_releases(10).await,
					Err(TidalError::Unexpected(_))
				),
				"{second}"
			);
		}
	}

	#[tokio::test]
	async fn v1_pages_preserve_release_filters_and_large_track_windows() {
		let server = MockServer::start(|req: MockRequest| async move {
			let page = if req.path.starts_with("/artists/10/albums?") {
				assert!(req.path.contains("limit=1"));
				assert!(req.path.contains("offset=3"));
				let id = if req.path.contains("filter=EPSANDSINGLES") {
					7
				} else {
					6
				};
				json!({"offset":3, "limit":1, "totalNumberOfItems":10, "items":[{"id":id}]})
			} else if req.path.starts_with("/artists/10/toptracks?") {
				assert!(req.path.contains("limit=21"));
				json!({"items":[{"id":4}]})
			} else {
				assert!(req.path.starts_with("/tracks/11/recommendations?"));
				assert!(req.path.contains("limit=2"));
				assert!(req.path.contains("offset=19"));
				json!({"items":[{"track":{"id":5}}]})
			};
			MockResponse::json(200, page.to_string())
		})
		.await;
		let api = browsing_api(&server, "US");
		let albums = api.get_artist_albums(10, 1, 3).await.expect("albums");
		assert_eq!(
			(albums.items[0].id, albums.total_number_of_items),
			(6, Some(10))
		);
		assert_eq!(
			api.get_artist_singles(10, 1, 3).await.expect("EPs").items[0].id,
			7
		);
		assert_eq!(
			api.get_artist_top_tracks(10, 21, 0)
				.await
				.expect("tracks")
				.items[0]
				.id,
			4
		);
		assert_eq!(
			api.get_track_recommendations(11, 2, 19)
				.await
				.expect("suggestions")
				.items[0]
				.track
				.id,
			5
		);
	}

	#[tokio::test]
	async fn ranked_reads_with_inline_credits_use_public_pages_through_forty_tracks() {
		let server = MockServer::start(|req: MockRequest| async move {
			let page = if req.path.starts_with("/artists/10/toptracks?") {
				assert!(req.path.contains("limit=41"));
				json!({"items":[{"id":42}]})
			} else if req.path.starts_with("/tracks/11/recommendations?") {
				assert!(req.path.contains("limit=41"));
				json!({"items":[{"track":{"id":42}}]})
			} else {
				assert!(req.path.contains("/relationships/"));
				assert!(req.path.contains("credits.artist"));
				tracks(13, &[41])
			};
			MockResponse::json(200, page.to_string())
		})
		.await;
		let mut api = browsing_api(&server, "US");
		api.track_metadata = Some(|_, _, _| {});
		for (limit, expected) in [(40, 41), (41, 42)] {
			let top = api.get_artist_top_tracks(10, limit, 0).await.expect("top");
			let similar = api
				.get_track_recommendations(11, limit, 0)
				.await
				.expect("similar");
			assert_eq!(top.items[0].id, expected);
			assert_eq!(similar.items[0].track.id, expected);
		}
	}

	#[tokio::test]
	async fn unsupported_v1_track_routes_fall_back_to_public_relationships() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if req.path.starts_with("/artists/10/toptracks?") {
					return MockResponse::json(404, "{}");
				}
				if req.path.starts_with("/tracks/11/recommendations?") {
					return MockResponse::json(405, "{}");
				}
				assert!(
					req.path.starts_with("/artists/10/relationships/tracks?")
						|| req
							.path
							.starts_with("/tracks/11/relationships/similarTracks?")
				);
				MockResponse::json(200, tracks(13, &[4]).to_string())
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		assert_eq!(
			api.get_artist_top_tracks(10, 21, 0)
				.await
				.expect("top")
				.items[0]
				.id,
			4
		);
		assert_eq!(
			api.get_track_recommendations(11, 21, 0)
				.await
				.expect("similar")
				.items[0]
				.track
				.id,
			4
		);
		assert_eq!(calls.load(Ordering::SeqCst), 4);
	}

	#[tokio::test]
	async fn failed_relationships_never_retry_another_api() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/artists/84/albums?"));
				match call {
					0 => MockResponse::json(429, "{}").with_header("Retry-After", "77"),
					1 => MockResponse::json(503, "{}"),
					_ => MockResponse::json(403, "{}"),
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		api.session
			.options
			.write()
			.expect("session")
			.max_http_retries = Some(0);
		assert!(matches!(
			api.get_artist_albums(84, 1, 0).await,
			Err(TidalError::RateLimitAfter(77))
		));
		assert!(matches!(
			api.get_artist_albums(84, 1, 0).await,
			Err(TidalError::ApiError(503, _))
		));
		assert!(matches!(
			api.get_artist_albums(84, 1, 0).await,
			Err(TidalError::ApiError(403, _))
		));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}
}
