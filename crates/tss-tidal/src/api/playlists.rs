use super::{
	TidalApi, best_artwork_url_owned, collect_pages, encode_path_segment, playlist_public,
};
use crate::config::OPENAPI_V2_URL;
use crate::error::TidalError;
use crate::models::{
	Playlist, PlaylistAttributesV2, PlaylistDetail, PlaylistDetailIncluded, SearchResultItems,
};
use crate::session::ApiVersion;
use crate::stack_buf::{IntBuf, StackStr};
use reqwest::{Method, Url};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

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

#[derive(Deserialize)]
struct Items {
	data: Option<Vec<Item>>,
	links: Option<Links>,
}

#[derive(Deserialize)]
struct Item {
	id: String,
	#[serde(rename = "type")]
	kind: ItemKind,
}

#[derive(Deserialize)]
enum ItemKind {
	#[serde(rename = "tracks")]
	Track,
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
struct Links {
	meta: Option<PageMeta>,
	next: Option<String>,
}

#[derive(Deserialize)]
struct PageMeta {
	#[serde(rename = "nextCursor")]
	next_cursor: Option<String>,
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
	async fn playlist_track_ids(
		&self,
		path: &str,
		first: Option<Items>,
		count: Option<i32>,
	) -> Result<Vec<String>, TidalError> {
		let mut page = match first {
			Some(items) if items.data.is_some() => items,
			_ if count == Some(0) => return Ok(Vec::new()),
			_ => {
				self.session
					.request(Method::GET, path, None, None, ApiVersion::OpenApi)
					.await?
			}
		};
		let mut tracks = Vec::with_capacity(count.unwrap_or_default().clamp(0, 10_000) as usize);
		let mut seen = HashSet::new();
		loop {
			let items = page
				.data
				.ok_or_else(|| TidalError::Unexpected("Missing Tidal playlist items".into()))?;
			tracks.extend(
				items
					.into_iter()
					.filter_map(|item| matches!(item.kind, ItemKind::Track).then_some(item.id)),
			);
			let Some(cursor) = page.links.map(Links::cursor).transpose()?.flatten() else {
				return Ok(tracks);
			};
			if seen.len() >= 512 || seen.contains(&cursor) {
				return Err(TidalError::Unexpected(
					"Invalid Tidal playlist pagination".into(),
				));
			}
			page = self
				.session
				.request(
					Method::GET,
					path,
					Some(&[("page[cursor]", &cursor)]),
					None,
					ApiVersion::OpenApi,
				)
				.await?;
			seen.insert(cursor);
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
		let track_ids = self
			.playlist_track_ids(path.as_str(), first, attrs.number_of_items)
			.await?;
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
