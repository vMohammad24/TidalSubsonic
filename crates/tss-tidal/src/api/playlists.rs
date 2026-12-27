use super::{
	TidalApi, best_artwork_url_owned, collect_pages, encode_path_segment, playlist_public,
};
use crate::config::OPENAPI_V2_URL;
use crate::error::TidalError;
use crate::models::{
	MixEndpointResponse, MixIncluded, MixPlaylistInfo, MixPlaylistResource, Playlist,
	PlaylistAttributesV2, PlaylistDetail, PlaylistDetailIncluded, PlaylistItemKind as ItemKind,
	PlaylistItems as Items, PlaylistLinks as Links, SearchResultItems,
};
use crate::session::ApiVersion;
use crate::stack_buf::{IntBuf, StackStr};
use reqwest::{Method, Url};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const MAX_MIX_CONTINUATIONS: usize = 32;
const MAX_PLAYLIST_CONTINUATIONS: usize = 512;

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

impl Links {
	fn cursor(self) -> Result<Option<String>, TidalError> {
		if let Some(cursor) = self
			.meta
			.and_then(|m| m.next_cursor)
			.filter(|s| !s.is_empty())
		{
			return Ok(Some(cursor));
		}
		let Some(next) = self.next.filter(|link| !link.is_empty()) else {
			return Ok(None);
		};
		let cursor = Url::parse(OPENAPI_V2_URL)
			.and_then(|base| base.join(&next))
			.ok()
			.and_then(|url| {
				url.query_pairs()
					.find(|(key, value)| key == "page[cursor]" && !value.is_empty())
					.map(|(_, value)| value.into_owned())
			})
			.ok_or_else(|| TidalError::Unexpected("Missing Tidal playlist page cursor".into()))?;
		Ok(Some(cursor))
	}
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
				self.session
					.request(Method::GET, path, None, None, ApiVersion::OpenApi)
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
					let seconds = lengths
						.and_then(|durations| {
							durations
								.get(&item.id)
								.or_else(|| page_lengths.get(&item.id))
						})
						.copied()
						.unwrap_or_default();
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
	) -> Result<Vec<MixPlaylistInfo>, TidalError> {
		let response = self
			.session
			.request::<MixEndpointResponse>(
				Method::GET,
				endpoint,
				Some(&[("include", "items,items.coverArt,items.items")]),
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
		let mut mixes = Vec::with_capacity(playlists.len());
		let mut pending = playlists
			.into_iter()
			.map(|pl| self.mix_summary(pl, &covers, &lengths));
		while let Some(first) = pending.next() {
			if let Some(second) = pending.next() {
				let (a, b) = tokio::join!(first, second);
				mixes.extend([a, b]);
			} else {
				mixes.push(first.await);
			}
		}
		Ok(mixes)
	}

	async fn mix_summary(
		&self,
		pl: MixPlaylistResource,
		covers: &HashMap<String, String>,
		lengths: &HashMap<String, i64>,
	) -> MixPlaylistInfo {
		let attrs = pl.attributes;
		let mut count = attrs.number_of_track_items.or(attrs.number_of_items);
		let mut duration = attrs.duration.as_deref().and_then(Self::playlist_duration);
		let (cover, items) = pl
			.relationships
			.map(|r| (r.cover_art, r.items))
			.unwrap_or_default();
		if (count.is_none() || duration.is_none())
			&& count != Some(0)
			&& let Some(page) = items.filter(|page| page.data.is_some())
			&& let Ok(id) = encode_path_segment(&pl.id)
		{
			let mut path = StackStr::<96>::new();
			path.push_str("/playlists/");
			path.push_str(&id);
			path.push_str("/relationships/items");
			let mut tracks = 0i32;
			let mut seconds = 0i64;
			let result = self
				.walk_playlist_tracks(
					path.as_str(),
					Some(*page),
					MAX_MIX_CONTINUATIONS,
					duration.is_none().then_some(lengths),
					|_, length| {
						tracks = tracks.saturating_add(1);
						seconds = seconds.saturating_add(length);
					},
				)
				.await;
			match result {
				Ok(()) => {
					count.get_or_insert(tracks);
					duration.get_or_insert(seconds);
				}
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
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/playlists");
		let path = path.as_str();
		let items = collect_pages(|limit, offset| async move {
			let mut limit_buf = IntBuf::new();
			let mut offset_buf = IntBuf::new();
			self.session
				.request(
					Method::GET,
					path,
					Some(&[
						("limit", limit_buf.format_u32(limit)),
						("offset", offset_buf.format_u32(offset)),
					]),
					None,
					ApiVersion::V1,
				)
				.await
		})
		.await?;
		let count = i32::try_from(items.len()).ok();
		Ok(SearchResultItems {
			items,
			limit: count,
			offset: Some(0),
			total_number_of_items: count,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};

	#[tokio::test]
	async fn mixes_reuse_nested_tracks_and_fetch_only_missing_totals() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if n == 0 {
					assert!(req.path.contains("items.items"));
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
			.fetch_mix_endpoint("/userDailyMixes/me")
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
			.fetch_mix_endpoint("/userDailyMixes/me")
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

	#[tokio::test]
	async fn user_playlists_follow_upstream_page_limit() {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/users/77/playlists?"));
			let body = if req.path.contains("offset=0") {
				r#"{"items":[{"uuid":"a"}],"limit":1,"offset":0,"totalNumberOfItems":2}"#
			} else {
				assert!(req.path.contains("offset=1"));
				r#"{"items":[{"uuid":"b"}],"limit":1,"offset":1,"totalNumberOfItems":2}"#
			};
			MockResponse::json(200, body)
		})
		.await;
		let api = browsing_api(&server, "US");
		let page = api
			.get_user_playlists(77)
			.await
			.expect("complete playlist list");
		assert_eq!(page.items.len(), 2);
		assert_eq!(page.items[0].uuid, "a");
		assert_eq!(page.items[1].uuid, "b");
		assert_eq!(page.offset, Some(0));
		assert_eq!(page.total_number_of_items, Some(2));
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
