use super::openapi::{ALBUM_INCLUDE, ARTIST_INCLUDE, Index, Link, TRACK_INCLUDE, prefixed};
use super::pagination::{self, Pager};
use super::{Album, Artist, SearchResultItems, StackStr, TidalApi, TidalError, Track};
use crate::models::RecommendationItem;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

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
		let params = &params[..count];
		let mut pager = Pager::default();
		let mut items = Vec::new();
		let mut total = None;
		let mut raw = 0usize;
		let mut matched = 0usize;
		let mut release_ids = HashSet::new();
		let filter_releases = matches!(relation, Relation::Releases(_));
		loop {
			let doc =
				pagination::page::<Vec<Link>>(self, path.as_str(), params, pager.cursor()).await?;
			if let Some(count) = doc.meta.total {
				if count < 0 || total.is_some_and(|n| n != count) {
					return Err(incomplete());
				}
				total = Some(count);
			}
			let more = pager.advance(doc.links)?;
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
			if !more || items.len() == limit as usize {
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
		map: impl Fn(Track) -> T,
	) -> Result<SearchResultItems<T>, TidalError> {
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
			.album_tracks_page(album_id, limit, offset, std::convert::identity)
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
	) -> Result<Vec<Arc<Track>>, TidalError> {
		let page = self
			.album_tracks_page(album_id, 10_000, 0, |mut track| {
				track.shrink_for_cache();
				Arc::new(track)
			})
			.await?;
		if page.total_number_of_items != Some(page.items.len() as i32) {
			return Err(incomplete());
		}
		Ok(page.items)
	}

	pub async fn get_all_artist_releases(&self, artist_id: i64) -> Result<Vec<Album>, TidalError> {
		let page = self.artist_releases(artist_id, 256_000, 0, None).await?;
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

	pub async fn get_artist_top_tracks(
		&self,
		artist_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<Track>, TidalError> {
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
			|index, link| index.artist(&link.id),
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
	use super::fixtures::{releases, tracks};
	use super::*;
	use crate::api::tests::browsing_api;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use serde_json::json;
	use std::sync::atomic::{AtomicUsize, Ordering};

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
		let server = MockServer::start(|_| async {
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
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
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
	async fn failed_relationships_never_retry_another_api() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let call = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/artists/84/relationships/albums?"));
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
