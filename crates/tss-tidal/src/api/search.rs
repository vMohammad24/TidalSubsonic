use super::catalog::{BATCH_SIZE, catalog_filter};
use super::openapi::{Index, Link, Resource};
use super::pagination::{self, Continuation, Meta, Pager};
use super::{
	ConfigurableTtlExpiry, SearchCacheKey, SearchCacheKeyRef, TidalApi, encode_path_segment,
};
use crate::error::TidalError;
use crate::models::{Album, SearchResult, SearchResultItems, Track};
use crate::session::ApiVersion;
use crate::stack_buf::{IntBuf, StackStr};
use moka::future::Cache;
use reqwest::Method;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

const MIXED: &str =
	"artists.profileArt,albums.artists,albums.coverArt,playlists.coverArt,videos.artists,tracks";
const ARTISTS: &str = "artists.profileArt";
const ALBUMS: &str = "albums.artists,albums.coverArt";
const TRACKS: &str = "tracks.artists,tracks.albums.artists,tracks.albums.coverArt";
const TRACK_DETAILS: &str = "artists,albums.artists,albums.coverArt";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) enum SearchScope {
	Mixed,
	Music {
		tracks: bool,
		albums: bool,
		artists: bool,
	},
}

impl SearchScope {
	fn types(self) -> &'static str {
		let Self::Music {
			tracks,
			artists,
			albums,
		} = self
		else {
			return "";
		};
		match (tracks, artists, albums) {
			(true, true, true) => "TRACKS,ARTISTS,ALBUMS",
			(true, true, false) => "TRACKS,ARTISTS",
			(true, false, true) => "TRACKS,ALBUMS",
			(false, true, true) => "ARTISTS,ALBUMS",
			(true, false, false) => "TRACKS",
			(false, true, false) => "ARTISTS",
			(false, false, true) => "ALBUMS",
			(false, false, false) => "",
		}
	}

	fn include(self) -> StackStr<160> {
		let mut include = StackStr::new();
		match self {
			Self::Mixed => include.push_str(MIXED),
			Self::Music {
				tracks,
				albums,
				artists,
			} => {
				for (enabled, path) in [(artists, ARTISTS), (albums, ALBUMS), (tracks, TRACKS)] {
					if enabled {
						if !include.as_str().is_empty() {
							include.push_str(",");
						}
						include.push_str(path);
					}
				}
			}
		}
		include
	}
}

static STARTS: LazyLock<Cache<SearchCacheKey, Arc<Results>>> = LazyLock::new(|| {
	Cache::builder()
		.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
		.max_capacity(128)
		.build()
});

#[derive(Deserialize)]
struct Results {
	id: String,
	#[serde(rename = "type")]
	kind: String,
	relationships: Sections,
}

#[derive(Deserialize)]
struct Sections {
	albums: Option<Section>,
	artists: Option<Section>,
	tracks: Option<Section>,
	playlists: Option<Section>,
	videos: Option<Section>,
}

#[derive(Deserialize)]
struct Section {
	data: Vec<Link>,
	#[serde(default)]
	links: Continuation,
	#[serde(default)]
	meta: Meta,
}

fn rejected_types(body: &str) -> bool {
	body.split([',', '\n']).any(|field| {
		let words = field
			.split(|c: char| !c.is_ascii_alphanumeric())
			.filter(|w| !w.is_empty());
		if !words.clone().any(|w| w.eq_ignore_ascii_case("types")) {
			return false;
		}
		let mut negated = false;
		for word in words {
			if [
				"unsupported",
				"invalid",
				"unknown",
				"unrecognized",
				"unexpected",
				"rejected",
			]
			.iter()
			.any(|reason| word.eq_ignore_ascii_case(reason))
				|| (negated
					&& (word.eq_ignore_ascii_case("supported")
						|| word.eq_ignore_ascii_case("allowed")))
			{
				return true;
			}
			negated = word.eq_ignore_ascii_case("not");
		}
		false
	})
}

fn incomplete() -> TidalError {
	TidalError::Unexpected("Incomplete Tidal search results".into())
}

struct SearchPage<'a> {
	api: &'a TidalApi,
	root: &'a Results,
	index: Index<'a>,
	scope: SearchScope,
	limit: usize,
	offset: usize,
}

impl SearchPage<'_> {
	async fn read(&self) -> Result<SearchResult, TidalError> {
		let (tracks, albums, artists) = match self.scope {
			SearchScope::Mixed => (true, true, true),
			SearchScope::Music {
				tracks,
				albums,
				artists,
			} => (tracks, albums, artists),
		};
		let mixed = self.scope == SearchScope::Mixed;
		let rel = &self.root.relationships;
		let (artists, albums, tracks, playlists, videos) = tokio::try_join!(
			self.section(artists, &rel.artists, "artists", ARTISTS, |i, id| i
				.artist(id)),
			self.section(albums, &rel.albums, "albums", ALBUMS, |i, id| i.album(id)),
			self.section(tracks, &rel.tracks, "tracks", TRACKS, |i, id| i.track(id)),
			self.section(
				mixed,
				&rel.playlists,
				"playlists",
				"playlists.coverArt",
				|i, id| i.playlist(id)
			),
			self.section(mixed, &rel.videos, "videos", "videos.artists", |i, id| i
				.video(id)),
		)?;
		Ok(SearchResult {
			artists,
			albums,
			tracks,
			playlists,
			videos,
		})
	}

	async fn section<T>(
		&self,
		enabled: bool,
		section: &Option<Section>,
		kind: &str,
		include: &str,
		decode: impl Fn(&Index<'_>, &str) -> Option<T>,
	) -> Result<Option<SearchResultItems<T>>, TidalError> {
		if !enabled {
			return Ok(None);
		}
		let section = section.as_ref().ok_or_else(incomplete)?;
		let end = self.offset + self.limit;
		let mut position = section.data.len();
		let mut pager = Pager::from_cached(&section.links);
		let mut more = pager.cursor().is_some();
		if position > BATCH_SIZE
			|| (more && position == 0)
			|| section
				.data
				.iter()
				.any(|link| link.kind != kind || link.id.is_empty())
			|| section
				.meta
				.total
				.is_some_and(|n| n < 0 || (n as usize) < position)
		{
			return Err(incomplete());
		}
		let links = &section.data[self.offset.min(position)..end.min(position)];
		let collect = |index: &Index<'_>| {
			links
				.iter()
				.map(|link| decode(index, &link.id))
				.collect::<Option<Vec<_>>>()
		};
		let mut items = match collect(&self.index) {
			Some(items) => items,
			None if kind == "tracks" && self.scope == SearchScope::Mixed => {
				let resources = self.fetch_tracks(links).await?;
				collect(&Index::new(&resources)).ok_or_else(incomplete)?
			}
			None => return Err(incomplete()),
		};
		if more && position < end {
			let id = encode_path_segment(&self.root.id)?;
			let path = format!("/searchResults/{id}/relationships/{kind}");
			let mut seen = section
				.data
				.iter()
				.map(|link| Cow::Borrowed(link.id.as_str()))
				.collect::<HashSet<_>>();
			while more && position < end {
				let page = pagination::page::<Vec<Link>>(
					self.api,
					&path,
					&[("include", include)],
					pager.cursor(),
				)
				.await?;
				more = pager.advance(page.links)?;
				let index = Index::new(&page.included);
				let before = position;
				for link in page.data {
					if link.kind != kind || link.id.is_empty() {
						return Err(incomplete());
					}
					if seen.contains(link.id.as_str()) {
						continue;
					}
					if position >= self.offset && position < end {
						items.push(decode(&index, &link.id).ok_or_else(incomplete)?);
					}
					seen.insert(Cow::Owned(link.id));
					position += 1;
				}
				if more && before == position {
					return Err(incomplete());
				}
			}
		}
		Ok(Some(SearchResultItems {
			items,
			limit: Some(self.limit as i32),
			offset: Some(self.offset as i32),
			total_number_of_items: if more {
				section.meta.total
			} else {
				Some(position as i32)
			},
		}))
	}

	async fn fetch_tracks(&self, links: &[Link]) -> Result<Vec<Resource>, TidalError> {
		let mut ids = [0; BATCH_SIZE];
		let mut count = 0;
		for link in links {
			let id = link
				.id
				.parse::<i64>()
				.ok()
				.filter(|v| *v > 0)
				.ok_or_else(incomplete)?;
			if !ids[..count].contains(&id) {
				ids[count] = id;
				count += 1;
			}
		}
		let filter = catalog_filter(&ids[..count])?;
		let mut response = pagination::page::<Vec<Resource>>(
			self.api,
			"/tracks",
			&[("filter[id]", filter.as_str()), ("include", TRACK_DETAILS)],
			None,
		)
		.await?;
		response.included.append(&mut response.data);
		Ok(response.included)
	}
}

impl TidalApi {
	pub async fn search_music(
		&self,
		query: &str,
		limit: u32,
		offset: u32,
		tracks: bool,
		albums: bool,
		artists: bool,
	) -> Result<Arc<crate::models::SharedSearchResult>, Arc<TidalError>> {
		if !(tracks || albums || artists) {
			return Ok(Arc::default());
		}
		self.search_scoped(
			query,
			limit,
			offset,
			SearchScope::Music {
				tracks,
				albums,
				artists,
			},
		)
		.await
	}

	pub async fn search_first_album(
		&self,
		query: &str,
	) -> Result<Option<Arc<Album>>, Arc<TidalError>> {
		let found = self.search_music(query, 1, 0, false, true, false).await?;
		Ok(found
			.albums
			.as_ref()
			.and_then(|p| p.items.first())
			.map(Arc::clone))
	}

	pub async fn search_first_track(
		&self,
		query: &str,
	) -> Result<Option<Arc<Track>>, Arc<TidalError>> {
		let found = self.search_music(query, 1, 0, true, false, false).await?;
		Ok(found
			.tracks
			.as_ref()
			.and_then(|p| p.items.first())
			.map(Arc::clone))
	}

	pub(super) async fn fetch_search(
		&self,
		query: &str,
		limit: u32,
		offset: u32,
		scope: SearchScope,
	) -> Result<SearchResult, TidalError> {
		let error = match self.search_by_offset(query, limit, offset, scope).await {
			Ok(page) => return Ok(page),
			Err(error @ TidalError::ApiError(405, _)) => error,
			Err(TidalError::ApiError(status @ (400 | 422), body))
				if scope != SearchScope::Mixed && rejected_types(&body) =>
			{
				TidalError::ApiError(status, body)
			}
			Err(error) => return Err(error),
		};
		let max = if scope == SearchScope::Mixed {
			BATCH_SIZE
		} else {
			3 * BATCH_SIZE
		};
		if limit == 0
			|| limit as usize > max
			|| offset > 500
			|| query.trim().is_empty()
			|| (query.len() > 256 && query.chars().take(257).count() > 256)
		{
			return Err(error);
		}
		let country = self.session.country_code_arc();
		let key = SearchCacheKeyRef {
			user_id: self.user_id(),
			country_code: &country,
			query,
			limit: 0,
			offset: 0,
			scope,
		};
		if offset >= BATCH_SIZE as u32
			&& let Some(root) = STARTS.get(&key).await
		{
			return SearchPage {
				api: self,
				root: &root,
				index: Index::new(&[]),
				scope,
				limit: limit as usize,
				offset: offset as usize,
			}
			.read()
			.await;
		}
		let include = scope.include();
		let response = pagination::page::<[Results; 1]>(
			self,
			"/searchResults",
			&[("filter[query]", query), ("include", include.as_str())],
			None,
		)
		.await?;
		let [root] = response.data;
		if root.kind != "searchResults" || root.id.is_empty() {
			return Err(incomplete());
		}
		let result = SearchPage {
			api: self,
			root: &root,
			index: Index::new(&response.included),
			scope,
			limit: limit as usize,
			offset: offset as usize,
		}
		.read()
		.await?;
		if limit >= BATCH_SIZE as u32 || offset > 0 {
			let key = SearchCacheKey::new(self.user_id(), country, query, 0, 0, scope);
			STARTS.insert(key, Arc::new(root)).await;
		}
		Ok(result)
	}

	async fn search_by_offset(
		&self,
		query: &str,
		limit: u32,
		offset: u32,
		scope: SearchScope,
	) -> Result<SearchResult, TidalError> {
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		let types = scope.types();
		let params = [
			("query", query),
			("limit", limit_buf.format_u32(limit)),
			("offset", offset_buf.format_u32(offset)),
			("types", types),
		];
		let params = if types.is_empty() {
			&params[..3]
		} else {
			&params[..]
		};
		self.session
			.request(Method::GET, "/search", Some(params), None, ApiVersion::V1)
			.await
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::{browsing_api, hydrated_search};
	use super::*;
	use crate::config::TidalCredentials;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use crate::session::{Session, SessionOptions};
	use std::sync::Arc;
	use std::sync::atomic::{AtomicUsize, Ordering};

	#[test]
	fn type_filter_rejection_requires_a_specific_error() {
		assert!(rejected_types("Parameter 'types' is not supported"));
		assert!(rejected_types(r#"{"message":"Invalid TYPES parameter"}"#));
		assert!(!rejected_types(
			r#"{"message":"Invalid query","path":"/search?types=TRACKS"}"#
		));
		assert!(!rejected_types("Invalid content typeset"));
	}

	#[tokio::test]
	async fn music_search_follows_only_requested_cursors_and_refills_overlapping_pages() {
		use serde_json::json;
		let starts = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&starts);
		let server = MockServer::start(move |r: MockRequest| {
			let initial = r.path.starts_with("/searchResults?");
			if initial {
				observed.fetch_add(1, Ordering::SeqCst);
			}
			async move {
				if r.path.starts_with("/search?") {
					assert!(r.path.contains("types=ARTISTS"));
					return MockResponse::json(422, r#"{"message":"Unsupported types filter"}"#);
				}
				assert!(r.path.contains("include=artists.profileArt"));
				let (range, next) = if initial {
					(1..=20, "A+B/")
				} else {
					assert!(
						r.path
							.starts_with("/searchResults/opaque/relationships/artists?")
					);
					if r.path.contains("page%5Bcursor%5D=A%2BB%2F") {
						(20..=39, "C")
					} else if r.path.contains("page%5Bcursor%5D=C") {
						(39..=58, "D")
					} else {
						assert!(r.path.contains("page%5Bcursor%5D=D"));
						(59..=60, "")
					}
				};
				let links = range
					.clone()
					.map(|id| json!({"id":id.to_string(),"type":"artists"}))
					.collect::<Vec<_>>();
				let entities = range
					.map(|id| {
						json!({
							"id":id.to_string(),"type":"artists","attributes":{"name":"Artist"}
						})
					})
					.collect::<Vec<_>>();
				let mut page = json!({"data":links,"links":{"meta":{"nextCursor":next}}});
				if initial {
					page = json!({"data":[{
						"type":"searchResults","id":"opaque","relationships":{"artists":page}
					}]});
				}
				page["included"] = entities.into();
				MockResponse::json(200, page.to_string())
			}
		})
		.await;
		let api = browsing_api(&server, "SEARCH_PAGES");
		let fetch = |offset| api.search_music("artist search", 20, offset, false, false, true);
		let first = fetch(0).await.expect("initial page");
		assert!(Arc::ptr_eq(&first, &fetch(0).await.expect("shared start")));
		for offset in [0, 20, 40] {
			let page = fetch(offset).await.expect("next artist page");
			assert!(page.tracks.is_none() && page.playlists.is_none() && page.albums.is_none());
			let artists = page.artists.as_ref().expect("artists");
			let expected = i64::from(offset) + 1;
			assert!(
				artists
					.items
					.iter()
					.map(|item| item.id)
					.eq(expected..expected + 20)
			);
			assert_eq!(artists.total_number_of_items, (offset == 40).then_some(60));
		}
		assert_eq!(starts.load(Ordering::SeqCst), 1);
	}

	#[tokio::test]
	async fn music_search_sends_only_requested_types_and_exact_windows_to_v1() {
		let requests = [
			(1, 0, true, false, false, "TRACKS"),
			(5, 1, false, false, true, "ARTISTS"),
			(10, 15, false, true, false, "ALBUMS"),
			(20, 40, true, false, true, "TRACKS,ARTISTS"),
			(60, 60, true, true, false, "TRACKS,ALBUMS"),
			(61, 61, false, true, true, "ARTISTS,ALBUMS"),
			(500, 1000, true, true, true, "TRACKS,ARTISTS,ALBUMS"),
		];
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |r: MockRequest| {
			let (limit, offset, _, _, _, types) = requests[seen.fetch_add(1, Ordering::SeqCst)];
			async move {
				assert!(r.path.starts_with("/search?"));
				assert!(r.path.contains(&format!("limit={limit}&offset={offset}&")));
				let url = reqwest::Url::parse(&format!("http://mock{}", r.path)).expect("url");
				let (_, value) = url
					.query_pairs()
					.find(|(k, _)| k == "types")
					.expect("types");
				assert_eq!(value, types);
				MockResponse::json(200, "{}")
			}
		})
		.await;
		let api = browsing_api(&server, "SEARCH_LIMIT");
		for (limit, offset, tracks, albums, artists, _) in requests {
			api.search_music("search windows", limit, offset, tracks, albums, artists)
				.await
				.expect("window");
		}
		assert_eq!(calls.load(Ordering::SeqCst), requests.len());
	}

	#[tokio::test]
	async fn search_batches_only_the_requested_tracks_and_preserves_duplicate_order() {
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |r: MockRequest| {
			seen.fetch_add(1, Ordering::SeqCst);
			async move {
				if r.path.starts_with("/search?") {
					assert!(!r.path.contains("types="));
					return MockResponse::json(405, "{}");
				}
				assert!(r.path.contains("countryCode=SEARCH_BATCH"));
				let mut document = hydrated_search();
				let included = document["included"].as_array_mut().expect("resources");
				if r.path.starts_with("/searchResults?") {
					assert!(r.path.contains("filter%5Bquery%5D=A+%26+B"));
					included.drain(2..4);
					MockResponse::json(200, document.to_string())
				} else {
					assert!(r.path.starts_with("/tracks?"));
					assert!(r.path.contains("filter%5Bid%5D=71603%2C71604&"));
					let tracks = included.drain(2..4).collect::<Vec<_>>();
					let result = serde_json::json!({"data":tracks,"included":included});
					MockResponse::json(200, result.to_string())
				}
			}
		})
		.await;
		let api = browsing_api(&server, "SEARCH_BATCH");
		let page = api
			.search_shared("A & B", 3, 5)
			.await
			.expect("public search page");
		let tracks = page.tracks.as_ref().expect("tracks");
		assert_eq!(
			(tracks.limit, tracks.offset, tracks.total_number_of_items),
			(Some(3), Some(5), Some(8))
		);
		assert!(tracks.items.iter().map(|t| t.id).eq([71603, 71604, 71603]));
		assert!(Arc::ptr_eq(&tracks.items[0], &tracks.items[2]));
		assert_eq!(tracks.items[0].album.id, 71602);
		assert_eq!(tracks.items[0].artist.id, 71601);
		assert_eq!(tracks.items[0].track_number, 2);
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn first_search_matches_share_cached_entities_without_masking_other_kinds() {
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |r: MockRequest| {
			let n = seen.fetch_add(1, Ordering::SeqCst);
			async move {
				use serde_json::json;
				assert!(r.path.starts_with("/search?"));
				assert!(r.path.contains("limit=1&offset=0"));
				let track = json!({"id":79603,"title":"Song"});
				let response = match n {
					0 => {
						assert!(r.path.contains("types=ALBUMS"));
						json!({"albums":{"items":[{"id":79602,"title":"Album"}]}})
					}
					1 => {
						assert!(r.path.contains("types=TRACKS"));
						json!({"tracks":{"items":[track]}})
					}
					_ => {
						assert!(!r.path.contains("types="));
						json!({
							"tracks":{"items":[track]},
							"playlists":{"items":[{"uuid":"scope-list","title":"List"}]},
							"videos":{"items":[{"id":79605,"duration":120}]}
						})
					}
				};
				MockResponse::json(200, response.to_string())
			}
		})
		.await;
		let api = browsing_api(&server, "SEARCH_SCOPE");
		let query = "album and artist";
		let (album, repeat) =
			tokio::try_join!(api.search_first_album(query), api.search_first_album(query))
				.expect("parallel lookups");
		assert!(Arc::ptr_eq(
			&album.expect("album"),
			&repeat.expect("shared")
		));
		let track = api
			.search_first_track(query)
			.await
			.expect("lookup")
			.expect("track");
		assert_eq!(track.id, 79603);
		let mixed = api.search_shared(query, 1, 0).await.expect("mixed search");
		assert_eq!(
			mixed.playlists.as_ref().expect("list").items[0].title,
			"List"
		);
		assert_eq!(mixed.videos.as_ref().expect("video").items[0].duration, 120);
		let cached = api
			.search_first_track(query)
			.await
			.expect("cached")
			.expect("match");
		assert!(Arc::ptr_eq(
			&cached,
			&mixed.tracks.as_ref().expect("tracks").items[0]
		));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}

	#[tokio::test]
	async fn search_outside_the_public_window_uses_one_offset_request() {
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |r: MockRequest| {
			seen.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(r.path.starts_with("/search?"));
				assert!(r.path.contains("limit=21&offset=10"));
				MockResponse::json(200, r#"{"artists":{"items":[{"id":714,"name":"Artist"}]}}"#)
			}
		})
		.await;
		let api = browsing_api(&server, "SEARCH_LARGE");
		let page = api.search("an artist", 21, 10).await.expect("legacy page");
		assert_eq!(page.artists.expect("artists").items[0].id, 714);
		assert_eq!(calls.load(Ordering::SeqCst), 1);
	}

	#[tokio::test]
	async fn unsupported_public_queries_do_not_retry_after_method_rejection() {
		let calls = Arc::new(AtomicUsize::new(0));
		let seen = Arc::clone(&calls);
		let server = MockServer::start(move |r: MockRequest| {
			seen.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(r.path.starts_with("/search?"));
				MockResponse::json(405, "{}")
			}
		})
		.await;
		let api = browsing_api(&server, "SEARCH_REJECT");
		let long = "z".repeat(257);
		let cases = [
			("  ", 1, 0),
			(&long, 1, 0),
			("music", 0, 0),
			("music", 21, 0),
			("music", 10, 501),
		];
		for (query, limit, offset) in cases {
			assert!(matches!(
				api.search(query, limit, offset).await,
				Err(TidalError::ApiError(405, _))
			));
		}
		assert_eq!(calls.load(Ordering::SeqCst), cases.len());
	}

	#[tokio::test]
	async fn search_does_not_retry_through_another_api_on_upstream_errors() {
		for status in [400, 401, 403, 422, 429, 503] {
			let calls = Arc::new(AtomicUsize::new(0));
			let observed = Arc::clone(&calls);
			let server = MockServer::start(move |r: MockRequest| {
				observed.fetch_add(1, Ordering::SeqCst);
				async move {
					assert!(r.path.starts_with("/search?"));
					MockResponse::json(status, r#"{"message":"Invalid search query"}"#)
				}
			})
			.await;
			let session = Session::new(
				SessionOptions {
					country_code: Some("SEARCH_ERRORS".into()),
					access_token: Some("tok".into()),
					credentials: Some(TidalCredentials::new("api-tok", "cid", "csec")),
					max_http_retries: Some(0),
					..Default::default()
				},
				None,
			)
			.with_test_endpoints(server.base_url.clone(), server.base_url.clone());
			let api = TidalApi::new(Arc::new(session), false);
			let error = api
				.search_music("nested search failures", 20, 0, true, true, true)
				.await
				.expect_err("error");
			let error = TidalError::from_shared(error);
			match status {
				401 => assert!(matches!(error, TidalError::Authentication(_))),
				429 => assert!(matches!(error, TidalError::RateLimit)),
				s => assert!(matches!(error, TidalError::ApiError(code, _) if code == s)),
			}
			assert_eq!(calls.load(Ordering::SeqCst), 1);
		}
	}
}
