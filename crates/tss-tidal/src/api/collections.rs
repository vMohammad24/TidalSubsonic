use super::TidalApi;
use super::catalog::Kind;
use super::openapi::{ALBUM_INCLUDE, ARTIST_INCLUDE, Index, Link, TRACK_INCLUDE, prefixed};
use super::pagination::{Pager, page};
use crate::error::TidalError;
use crate::favorites::{add_favorite, add_favorite_str, remove_favorite, with_favorite_date};
use crate::models::{Album, Artist, FavoriteItem, SearchResultItems, Track};
use crate::session::ApiVersion;
use crate::stack_buf::{IntBuf, StackStr};
use chrono::{SecondsFormat, Utc};
use reqwest::Method;
use serde::{Deserialize, Serialize, Serializer, de::DeserializeOwned, ser::SerializeSeq};

const CHANGE_LIMIT: usize = 50;

struct Collection {
	root: &'static str,
	kind: &'static str,
	sort: &'static str,
	include: &'static str,
}

const TRACKS: Collection = Collection {
	root: "/userCollectionTracks/me",
	kind: "tracks",
	sort: "title",
	include: TRACK_INCLUDE,
};
const ALBUMS: Collection = Collection {
	root: "/userCollectionAlbums/me",
	kind: "albums",
	sort: "title",
	include: ALBUM_INCLUDE,
};
const ARTISTS: Collection = Collection {
	root: "/userCollectionArtists/me",
	kind: "artists",
	sort: "name",
	include: ARTIST_INCLUDE,
};

impl Collection {
	fn items(&self) -> StackStr<96> {
		let mut path = StackStr::new();
		path.push_str(self.root);
		path.push_str("/relationships/items");
		path
	}
}

#[derive(Deserialize)]
struct Library {
	attributes: Counts,
}

#[derive(Deserialize)]
struct Counts {
	#[serde(rename = "numberOfItems")]
	total: i32,
}

#[derive(Serialize)]
struct Change<'a> {
	data: Batch<'a>,
}

struct Batch<'a> {
	ids: &'a [i64],
	kind: &'static str,
}

impl Serialize for Batch<'_> {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		#[derive(Serialize)]
		struct Item<'a> {
			id: &'a str,
			#[serde(rename = "type")]
			kind: &'static str,
		}

		let mut seq = serializer.serialize_seq(Some(self.ids.len()))?;
		let mut buf = IntBuf::new();
		for &id in self.ids {
			seq.serialize_element(&Item {
				id: buf.format_i64(id),
				kind: self.kind,
			})?;
		}
		seq.end()
	}
}

#[derive(Deserialize)]
struct Acknowledgement {
	data: Option<Vec<Link>>,
	meta: Option<ChangeMeta>,
}

#[derive(Deserialize)]
struct ChangeMeta {
	#[serde(default)]
	skipped: Vec<Skipped>,
}

#[derive(Deserialize)]
struct Skipped {
	id: String,
	#[serde(rename = "type")]
	kind: String,
	reason: String,
}

impl Acknowledgement {
	fn status(
		&mut self,
		kind: &'static str,
		id: &str,
		add: bool,
	) -> Result<Option<String>, TidalError> {
		if let Some(skipped) = self
			.meta
			.as_ref()
			.and_then(|m| m.skipped.iter().find(|i| i.kind == kind && i.id == id))
		{
			return match skipped.reason.as_str() {
				"ALREADY_PRESENT" if add => Ok(None),
				"NOT_FOUND" => Err(TidalError::ResourceNotFound(kind.into(), id.into())),
				_ => Err(TidalError::Unexpected(
					"Tidal skipped a favorite change".into(),
				)),
			};
		}
		match &mut self.data {
			Some(data) => {
				if let Some(index) = data.iter().position(|i| i.kind == kind && i.id == id) {
					return Ok(data.swap_remove(index).meta.added_at);
				}
			}
			None if !add => return Ok(None),
			None => {}
		}
		Err(TidalError::Unexpected(
			"Missing favorite in Tidal response".into(),
		))
	}
}

impl TidalApi {
	pub async fn get_favorite_tracks(
		&self,
		user_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<FavoriteItem<Track>>, TidalError> {
		if self.user_id() != Some(user_id) {
			return self.user_favorites(&TRACKS, user_id, limit, offset).await;
		}
		self.favorites(&TRACKS, limit, offset, |index, id| index.track(id))
			.await
	}

	pub async fn get_all_favorite_tracks(&self) -> Result<Vec<FavoriteItem<Track>>, TidalError> {
		self.favorites(&TRACKS, i32::MAX as u32, 0, |index, id| index.track(id))
			.await
			.map(|page| page.items)
	}

	pub async fn get_favorite_albums(
		&self,
		user_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<FavoriteItem<Album>>, TidalError> {
		if self.user_id() != Some(user_id) {
			return self.user_favorites(&ALBUMS, user_id, limit, offset).await;
		}
		self.favorites(&ALBUMS, limit, offset, |index, id| index.album(id))
			.await
	}

	pub async fn get_all_favorite_albums(&self) -> Result<Vec<FavoriteItem<Album>>, TidalError> {
		self.favorites(&ALBUMS, i32::MAX as u32, 0, |index, id| index.album(id))
			.await
			.map(|page| page.items)
	}

	pub async fn get_favorite_artists(
		&self,
		user_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<FavoriteItem<Artist>>, TidalError> {
		if self.user_id() != Some(user_id) {
			return self.user_favorites(&ARTISTS, user_id, limit, offset).await;
		}
		self.favorites(&ARTISTS, limit, offset, |index, id| index.artist(id))
			.await
	}

	pub async fn get_all_favorite_artists(&self) -> Result<Vec<FavoriteItem<Artist>>, TidalError> {
		self.favorites(&ARTISTS, i32::MAX as u32, 0, |index, id| index.artist(id))
			.await
			.map(|page| page.items)
	}

	async fn user_favorites<T: Default + DeserializeOwned>(
		&self,
		collection: &Collection,
		user_id: i64,
		limit: u32,
		offset: u32,
	) -> Result<SearchResultItems<FavoriteItem<T>>, TidalError> {
		let mut path = StackStr::<64>::new();
		path.push_str("/users/");
		path.push_i64(user_id);
		path.push_str("/favorites/");
		path.push_str(collection.kind);
		let mut limit_buf = IntBuf::new();
		let mut offset_buf = IntBuf::new();
		self.session
			.request(
				Method::GET,
				path.as_str(),
				Some(&[
					("limit", limit_buf.format_u32(limit)),
					("offset", offset_buf.format_u32(offset)),
				]),
				None,
				ApiVersion::V1,
			)
			.await
	}

	async fn favorites<T>(
		&self,
		collection: &Collection,
		limit: u32,
		offset: u32,
		decode: impl Fn(&Index<'_>, &str) -> Option<T>,
	) -> Result<SearchResultItems<FavoriteItem<T>>, TidalError> {
		let include = prefixed("items", collection.include);
		let params = [
			("include", include.as_str()),
			("sort", collection.sort),
			("includeLinkage", "items.credits.artist"),
		];
		let params = if self.track_metadata.is_some() && collection.kind == "tracks" {
			&params[..]
		} else {
			&params[..2]
		};
		let path = collection.items();
		let mut pager = Pager::default();
		let mut items = Vec::new();
		let mut total = None;
		let mut seen = 0usize;
		let end = (offset as usize).saturating_add(limit as usize);
		while limit != 0 && seen < end {
			let current = page::<Vec<Link>>(self, path.as_str(), params, pager.cursor()).await?;
			total = total.or(current.meta.total);
			let start = (offset as usize).saturating_sub(seen);
			let received = current.data.len();
			let stop = received.min(end - seen);
			if start < stop {
				let index = Index::with_metadata(self, &current.included);
				items.reserve(stop - start);
				for link in current.data.into_iter().skip(start).take(stop - start) {
					if link.kind != collection.kind {
						return Err(TidalError::Unexpected("Invalid Tidal favorite type".into()));
					}
					if collection.kind == "tracks"
						&& index.streamable("tracks", &link.id) == Some(false)
					{
						continue;
					}
					let item = decode(&index, &link.id).ok_or_else(|| {
						TidalError::Unexpected("Incomplete Tidal favorite".into())
					})?;
					items.push(FavoriteItem {
						created: link.meta.added_at.unwrap_or_default(),
						item,
					});
				}
			}
			seen += received;
			if !pager.advance(current.links)? {
				total = total.or(i32::try_from(seen).ok());
				break;
			}
			if received == 0 {
				return Err(TidalError::Unexpected("Empty Tidal collection page".into()));
			}
		}
		let total = match total {
			Some(n) => n,
			None => {
				page::<Library>(self, collection.root, &[], None)
					.await?
					.data
					.attributes
					.total
			}
		};
		if total < 0 {
			return Err(TidalError::Unexpected(
				"Invalid Tidal collection size".into(),
			));
		}
		Ok(SearchResultItems {
			items,
			limit: i32::try_from(limit).ok(),
			offset: i32::try_from(offset).ok(),
			total_number_of_items: Some(total),
		})
	}

	pub async fn change_favorites(
		&self,
		kind: Kind,
		ids: impl IntoIterator<Item = i64>,
		add: bool,
	) -> Result<(), TidalError> {
		let user_id = self.user_id().ok_or_else(|| {
			TidalError::Authentication("User ID required for favorite operations".into())
		})?;
		let collection = match kind {
			Kind::Track => &TRACKS,
			Kind::Album => &ALBUMS,
			Kind::Artist => &ARTISTS,
		};
		let path = collection.items();
		let mut ids = ids.into_iter();
		let mut batch = [0; CHANGE_LIMIT];
		let mut failure = None;
		loop {
			let mut count = 0;
			for id in ids.by_ref() {
				if id <= 0 {
					failure.get_or_insert_with(|| {
						TidalError::Unexpected("Invalid favorite ID".into())
					});
					continue;
				}
				if batch[..count].contains(&id) {
					continue;
				}
				batch[count] = id;
				count += 1;
				if count == CHANGE_LIMIT {
					break;
				}
			}
			if count == 0 {
				break;
			}
			let ids = &batch[..count];
			let body = Change {
				data: Batch {
					ids,
					kind: collection.kind,
				},
			};
			let mut response = self
				.session
				.request_json::<Option<Acknowledgement>, _>(
					if add { Method::POST } else { Method::DELETE },
					path.as_str(),
					None,
					&body,
					ApiVersion::OpenApi,
				)
				.await?;
			let mut now = None;
			let mut buf = IntBuf::new();
			for &id in ids {
				let created = match &mut response {
					Some(reply) => match reply.status(collection.kind, buf.format_i64(id), add) {
						Ok(created) => created,
						Err(error) => {
							failure.get_or_insert(error);
							continue;
						}
					},
					None => None,
				};
				if !add {
					remove_favorite(user_id, id);
				} else if let Some(date) = created.filter(|date| !date.is_empty()) {
					add_favorite(user_id, id, date);
				} else if with_favorite_date(user_id, id, |_| ()).is_none() {
					let date = now.get_or_insert_with(|| {
						Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
					});
					add_favorite_str(user_id, id, date);
				}
			}
			if count < CHANGE_LIMIT {
				break;
			}
		}
		failure.map_or(Ok(()), Err)
	}

	pub async fn add_favorite_track(&self, track_id: i64) -> Result<(), TidalError> {
		self.change_favorites(Kind::Track, [track_id], true).await
	}

	pub async fn remove_favorite_track(&self, track_id: i64) -> Result<(), TidalError> {
		self.change_favorites(Kind::Track, [track_id], false).await
	}

	pub async fn add_favorite_album(&self, album_id: i64) -> Result<(), TidalError> {
		self.change_favorites(Kind::Album, [album_id], true).await
	}

	pub async fn remove_favorite_album(&self, album_id: i64) -> Result<(), TidalError> {
		self.change_favorites(Kind::Album, [album_id], false).await
	}

	pub async fn add_favorite_artist(&self, artist_id: i64) -> Result<(), TidalError> {
		self.change_favorites(Kind::Artist, [artist_id], true).await
	}

	pub async fn remove_favorite_artist(&self, artist_id: i64) -> Result<(), TidalError> {
		self.change_favorites(Kind::Artist, [artist_id], false)
			.await
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::favorites::get_favorite_date;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};

	fn client(server: &MockServer, user: i64) -> TidalApi {
		let mut api = browsing_api(server, "US");
		Arc::get_mut(&mut api.session)
			.expect("unique test session")
			.user_id = Some(user);
		api
	}

	#[tokio::test]
	async fn collection_pages_preserve_order_dates_and_total_across_windows()
	-> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert_eq!(req.method, "GET");
				assert_eq!(req.headers["accept"], "application/vnd.api+json");
				if req.path.starts_with("/userCollectionArtists/me?") {
					assert!(!req.path.contains("include"));
					return MockResponse::json(
						200,
						r#"{"data":{"attributes":{"numberOfItems":4}}}"#,
					);
				}
				assert!(
					req.path
						.starts_with("/userCollectionArtists/me/relationships/items?")
				);
				assert!(req.path.contains("sort=name"));
				assert!(
					req.path
						.contains("include=items%2Citems.profileArt%2Citems.roles")
				);
				if !req.path.contains("page%5Bcursor%5D") {
					return MockResponse::json(
						200,
						r#"{
						"data":[
								{"type":"artists","id":"2","meta":{"addedAt":"2025-03-04T00:00:00Z"}},
								{"type":"artists","id":"1","meta":{"addedAt":"2025-03-03T00:00:00Z"}}
							],"links":{"meta":{"nextCursor":"abc+1="}},
						"included":[
							{"type":"artists","id":"1","attributes":{"name":"A"}},
							{"type":"artists","id":"2","attributes":{"name":"B"}}
						]}"#,
					);
				}
				assert!(req.path.contains("page%5Bcursor%5D=abc%2B1%3D"));
				MockResponse::json(
					200,
					r#"{
					"data":[
						{"type":"artists","id":"3","meta":{"addedAt":"2025-03-02T00:00:00Z"}},
						{"type":"artists","id":"4","meta":{"addedAt":"2025-03-01T00:00:00Z"}}
					],
					"included":[
						{"type":"artists","id":"4","attributes":{"name":"D"}},
						{"type":"artists","id":"3","attributes":{"name":"C"}}
					]}"#,
				)
			}
		})
		.await;
		let api = client(&server, 77);
		let window = api.get_favorite_artists(77, 2, 1).await?;
		assert_eq!(
			(window.offset, window.limit, window.total_number_of_items),
			(Some(1), Some(2), Some(4))
		);
		assert!(window.items.iter().map(|fav| fav.item.id).eq([1, 3]));
		assert_eq!(window.items[0].created, "2025-03-03T00:00:00Z");
		assert_eq!(window.items[1].created, "2025-03-02T00:00:00Z");
		let all = api.get_all_favorite_artists().await?;
		assert!(all.iter().map(|fav| fav.item.id).eq([2, 1, 3, 4]));
		let short = api.get_favorite_artists(77, 1, 0).await?;
		assert_eq!(short.items[0].item.id, 2);
		assert_eq!(short.total_number_of_items, Some(4));
		let empty = api.get_favorite_artists(77, 2, 20).await?;
		assert!(empty.items.is_empty());
		assert_eq!(empty.total_number_of_items, Some(4));
		assert_eq!(calls.load(Ordering::SeqCst), 8);
		Ok(())
	}

	#[tokio::test]
	async fn favorite_tracks_decode_album_and_artist_relationships() -> Result<(), TidalError> {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(
				req.path
					.starts_with("/userCollectionTracks/me/relationships/items?")
			);
			assert!(req.path.contains("sort=title"));
			assert!(req.path.contains("items.albums.artists"));
			assert!(req.path.contains("items.albums.coverArt"));
			if !req.path.contains("page%5Bcursor%5D=second") {
				return MockResponse::json(
					200,
					r#"{
					"data":[{"type":"tracks","id":"8"}],
					"links":{"meta":{"nextCursor":"second"}},
					"included":[{"type":"tracks","id":"8","attributes":{"title":"Unavailable"}}]
				}"#,
				);
			}
			MockResponse::json(
				200,
				r#"{
				"data":[
					{"type":"tracks","id":"9","meta":{"addedAt":"2021-01-01T00:00:00Z"}}
				],
				"included":[
					{"type":"artists","id":"6","attributes":{"name":"Singer"}},
					{"type":"albums","id":"7","attributes":{"title":"Record"},
						"relationships":{"artists":{"data":[{"type":"artists","id":"6"}]}}},
					{"type":"tracks","id":"9",
						"attributes":{"title":"Song","duration":"PT3M","explicit":false,
							"availability":["STREAM"]},
						"relationships":{
							"artists":{"data":[{"type":"artists","id":"6"}]},
							"albums":{"data":[{"type":"albums","id":"7",
								"meta":{"trackNumber":8,"volumeNumber":2}}]}
						}}
				]}"#,
			)
		})
		.await;
		let api = client(&server, 75);
		let window = api.get_favorite_tracks(75, 2, 0).await?;
		assert_eq!(window.total_number_of_items, Some(2));
		assert_eq!(window.items.len(), 1);
		assert_eq!(window.items[0].item.id, 9);
		let favorites = api.get_all_favorite_tracks().await?;
		assert_eq!(favorites.len(), 1);
		assert_eq!(favorites[0].created, "2021-01-01T00:00:00Z");
		let song = &favorites[0].item;
		assert_eq!((song.id, song.album.id, song.artist.id), (9, 7, 6));
		assert_eq!(
			(song.track_number, song.volume_number, song.duration),
			(8, 2, 180)
		);
		Ok(())
	}

	#[tokio::test]
	async fn foreign_user_favorites_never_query_the_current_collection() -> Result<(), TidalError> {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/users/45/favorites/albums?"));
			assert!(req.path.contains("limit=2&offset=3"));
			MockResponse::json(
				200,
				r#"{"items":[{"item":{"id":8},"created":"2022-03-21"}],
				"limit":2,"offset":3,"totalNumberOfItems":4}"#,
			)
		})
		.await;
		let page = client(&server, 44).get_favorite_albums(45, 2, 3).await?;
		assert_eq!(page.total_number_of_items, Some(4));
		assert_eq!(page.items[0].item.id, 8);
		assert_eq!(page.items[0].created, "2022-03-21");
		Ok(())
	}

	#[tokio::test]
	async fn missing_favorite_data_never_returns_a_partial_library() {
		let server = MockServer::start(|req: MockRequest| async move {
			assert!(
				req.path
					.starts_with("/userCollectionAlbums/me/relationships/items?")
			);
			MockResponse::json(200, r#"{"data":[{"type":"albums","id":"9"}]}"#)
		})
		.await;
		assert!(client(&server, 88).get_all_favorite_albums().await.is_err());
	}

	#[tokio::test]
	async fn favorite_changes_use_json_relationships_and_server_dates() -> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				let (path, kind, id) = match n / 2 {
					0 => ("Tracks", "tracks", "11"),
					1 => ("Albums", "albums", "12"),
					_ => ("Artists", "artists", "13"),
				};
				assert!(
					req.path
						.starts_with(&format!("/userCollection{path}/me/relationships/items?"))
				);
				assert_eq!(req.headers["content-type"], "application/vnd.api+json");
				assert_eq!(req.headers["accept"], "application/vnd.api+json");
				assert_eq!(
					serde_json::from_str::<serde_json::Value>(&req.body).expect("payload"),
					serde_json::json!({"data":[{"type":kind,"id":id}]})
				);
				if n.is_multiple_of(2) {
					assert_eq!(req.method, "POST");
					MockResponse::json(
						200,
						serde_json::json!({
							"data":[{"type":kind,"id":id,"meta":{"addedAt":"2025-04-11T14:20:00Z"}}]
						})
						.to_string(),
					)
				} else {
					assert_eq!(req.method, "DELETE");
					if n == 3 {
						MockResponse::json(204, "")
					} else {
						MockResponse::json(200, r#"{"links":{"self":"/items"}}"#)
					}
				}
			}
		})
		.await;
		let user = 874031;
		let api = client(&server, user);
		let date = Some("2025-04-11T14:20:00Z");
		api.add_favorite_track(11).await?;
		assert_eq!(get_favorite_date(user, 11).as_deref(), date);
		api.remove_favorite_track(11).await?;
		assert_eq!(get_favorite_date(user, 11), None);
		api.add_favorite_album(12).await?;
		assert_eq!(get_favorite_date(user, 12).as_deref(), date);
		api.remove_favorite_album(12).await?;
		assert_eq!(get_favorite_date(user, 12), None);
		api.add_favorite_artist(13).await?;
		assert_eq!(get_favorite_date(user, 13).as_deref(), date);
		api.remove_favorite_artist(13).await?;
		assert_eq!(get_favorite_date(user, 13), None);
		assert_eq!(calls.load(Ordering::SeqCst), 6);
		Ok(())
	}

	#[tokio::test]
	async fn skipped_and_failed_favorite_changes_do_not_overwrite_cached_dates()
	-> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				match n {
					0 => MockResponse::json(
						200,
						r#"{"data":[],"meta":{"skipped":[
						{"type":"albums","id":"31","reason":"ALREADY_PRESENT"}]}}"#,
					),
					1 => MockResponse::json(
						200,
						r#"{"data":[],"meta":{"skipped":[
						{"type":"albums","id":"32","reason":"NOT_FOUND"}]}}"#,
					),
					2 => MockResponse::json(500, "{}"),
					3 => MockResponse::json(429, "{}"),
					_ => MockResponse::json(401, "{}"),
				}
			}
		})
		.await;
		let user = 874032;
		let api = client(&server, user);
		add_favorite(user, 31, "original".to_owned());
		api.add_favorite_album(31).await?;
		assert!(matches!(
			api.add_favorite_album(32).await,
			Err(TidalError::ResourceNotFound(..))
		));
		assert!(matches!(
			api.remove_favorite_album(31).await,
			Err(TidalError::ApiError(500, _))
		));
		assert!(matches!(
			api.add_favorite_album(32).await,
			Err(TidalError::RateLimit)
		));
		assert!(api.add_favorite_album(32).await.is_err());
		assert_eq!(get_favorite_date(user, 31).as_deref(), Some("original"));
		assert_eq!(get_favorite_date(user, 32), None);
		assert_eq!(calls.load(Ordering::SeqCst), 5);
		Ok(())
	}
	#[tokio::test]
	async fn favorites_split_both_mutations_at_fifty_and_keep_request_order()
	-> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(
					req.path
						.starts_with("/userCollectionArtists/me/relationships/items?")
				);
				assert_eq!(req.method, if n < 2 { "POST" } else { "DELETE" });
				let payload: serde_json::Value = serde_json::from_str(&req.body).expect("payload");
				let data = payload["data"].as_array().expect("items");
				let start = if n.is_multiple_of(2) { 1 } else { 51 };
				assert_eq!(data.len(), if start == 1 { 50 } else { 3 });
				for (i, entry) in data.iter().enumerate() {
					assert_eq!(entry["id"], (start + i).to_string());
					assert_eq!(entry["type"], "artists");
				}
				if n < 2 {
					MockResponse::json(200, req.body)
				} else {
					MockResponse::json(200, r#"{"links":{"self":"/items"}}"#)
				}
			}
		})
		.await;
		let user = 874033;
		let api = client(&server, user);
		api.change_favorites(Kind::Artist, 1..=53, true).await?;
		assert!((1..=53).all(|id| get_favorite_date(user, id).is_some()));
		api.change_favorites(Kind::Artist, 1..=53, false).await?;
		assert!((1..=53).all(|id| get_favorite_date(user, id).is_none()));
		assert_eq!(calls.load(Ordering::SeqCst), 4);
		Ok(())
	}

	#[tokio::test]
	async fn mixed_acknowledgements_only_change_confirmed_favorites() {
		let server = MockServer::start(|req: MockRequest| async move {
			if req.method == "DELETE" {
				return MockResponse::json(
					200,
					r#"{
					"data":[{"type":"albums","id":"42"}],
					"meta":{"skipped":[{"type":"albums","id":"43","reason":"NOT_FOUND"}]}
				}"#,
				);
			}
			MockResponse::json(
				200,
				r#"{
				"data":[
					{"type":"albums","id":"46","meta":{"addedAt":"second"}},
					{"type":"albums","id":"41","meta":{"addedAt":"first"}},
					{"type":"tracks","id":"45"},
					{"type":"albums","id":"99"}
				],
				"meta":{"skipped":[
					{"type":"albums","id":"42","reason":"ALREADY_PRESENT"},
					{"type":"albums","id":"43","reason":"NOT_FOUND"}
				]}
			}"#,
			)
		})
		.await;
		let user = 874034;
		let api = client(&server, user);
		for id in 42..=45 {
			add_favorite_str(user, id, "original");
		}
		let result = api.change_favorites(Kind::Album, 41..=46, true).await;
		assert!(matches!(result, Err(TidalError::ResourceNotFound(..))));
		assert_eq!(get_favorite_date(user, 41).as_deref(), Some("first"));
		for id in 42..=45 {
			assert_eq!(get_favorite_date(user, id).as_deref(), Some("original"));
		}
		assert_eq!(get_favorite_date(user, 46).as_deref(), Some("second"));
		assert_eq!(get_favorite_date(user, 99), None);
		assert!(
			api.change_favorites(Kind::Album, 42..=44, false)
				.await
				.is_err()
		);
		assert_eq!(get_favorite_date(user, 42), None);
		for id in 43..=44 {
			assert_eq!(get_favorite_date(user, id).as_deref(), Some("original"));
		}
	}

	#[tokio::test]
	async fn failed_favorite_batch_does_not_retry_or_change_remaining_ids() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if n == 0 {
					MockResponse::json(200, req.body)
				} else {
					MockResponse::json(503, "{}")
				}
			}
		})
		.await;
		let user = 874035;
		let api = client(&server, user);
		let result = api.change_favorites(Kind::Track, 1..=101, true).await;
		assert!(matches!(result, Err(TidalError::ApiError(503, _))));
		assert!((1..=50).all(|id| get_favorite_date(user, id).is_some()));
		assert!((51..=101).all(|id| get_favorite_date(user, id).is_none()));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}
}
