use super::TidalApi;
use crate::error::TidalError;
use crate::session::ApiVersion;
use crate::stack_buf::StackStr;
use reqwest::Method;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

pub const BATCH_SIZE: usize = 20;

pub type TrackMetadataSink = fn(&TidalApi, i64, &dyn Fn() -> Option<Metadata>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
	Track,
	Album,
	Artist,
}

#[derive(Debug)]
pub struct Credit {
	pub name: Arc<str>,
	pub role: Arc<str>,
	pub artist_id: Option<Arc<str>>,
}

#[derive(Debug, Default)]
pub struct Metadata {
	pub track_ids: Vec<i64>,
	pub genres: Vec<Arc<str>>,
	pub providers: Vec<Arc<str>>,
	pub roles: Vec<Arc<str>>,
	pub moods: Vec<Arc<str>>,
	pub album_artists: Vec<(Arc<str>, Arc<str>)>,
	pub credits: Vec<Credit>,
	pub release_date: Option<Arc<str>>,
	pub created_at: Option<Arc<str>>,
	pub bpm: Option<f64>,
	pub isrc: Option<Arc<str>>,
	pub version: Option<Arc<str>>,
	pub album_type: Option<Arc<str>>,
}

#[derive(Deserialize)]
struct Document {
	data: Vec<Resource>,
	#[serde(default)]
	included: Vec<Resource>,
}

#[derive(Clone, Copy, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "camelCase")]
enum ResourceType {
	Albums,
	Tracks,
	Artists,
	ArtistRoles,
	Genres,
	Credits,
	Providers,
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
struct Resource {
	id: Arc<str>,
	#[serde(rename = "type")]
	kind: ResourceType,
	#[serde(default)]
	attributes: Attributes,
	#[serde(default)]
	relationships: Option<Box<Relationships>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Attributes {
	#[serde(alias = "genreName")]
	name: Option<Arc<str>>,
	role: Option<Arc<str>>,
	release_date: Option<Arc<str>>,
	created_at: Option<Arc<str>>,
	bpm: Option<f64>,
	isrc: Option<Arc<str>>,
	version: Option<Arc<str>>,
	album_type: Option<Arc<str>>,
	#[serde(rename = "type")]
	legacy_album_type: Option<Arc<str>>,
	#[serde(default)]
	tone_tags: Vec<Arc<str>>,
}

#[derive(Deserialize)]
struct Link {
	id: Arc<str>,
	#[serde(rename = "type")]
	kind: ResourceType,
}

#[derive(Default, Deserialize)]
struct Collection {
	#[serde(default)]
	data: Vec<Link>,
}

#[derive(Default, Deserialize)]
struct ArtistLink {
	data: Option<Link>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Relationships {
	genres: Collection,
	providers: Collection,
	roles: Collection,
	items: Collection,
	credits: Collection,
	albums: Collection,
	artists: Collection,
	artist: ArtistLink,
}

type Included<'a> = HashMap<(ResourceType, &'a str), &'a Resource>;

impl Collection {
	fn resolve<'a>(&'a self, included: &'a Included<'a>) -> impl Iterator<Item = &'a Resource> {
		self.data
			.iter()
			.filter_map(|link| included.get(&(link.kind, link.id.as_ref())).copied())
	}

	fn names<'a>(&'a self, included: &'a Included<'a>) -> impl Iterator<Item = Arc<str>> + 'a {
		self.resolve(included).filter_map(Resource::name).cloned()
	}
}

impl Resource {
	fn name(&self) -> Option<&Arc<str>> {
		self.attributes
			.name
			.as_ref()
			.filter(|name| !name.is_empty())
	}

	fn credit(&self) -> Option<Credit> {
		let artist_id = self
			.relationships
			.as_ref()
			.and_then(|rel| rel.artist.data.as_ref())
			.map(|artist| Arc::clone(&artist.id));
		Some(Credit {
			name: Arc::clone(self.name()?),
			role: Arc::clone(self.attributes.role.as_ref()?),
			artist_id,
		})
	}

	fn metadata(self, included: &Included<'_>) -> Metadata {
		let mut result = Metadata {
			moods: self.attributes.tone_tags,
			release_date: self.attributes.release_date,
			created_at: self.attributes.created_at,
			bpm: self
				.attributes
				.bpm
				.filter(|bpm| *bpm > 0.0 && bpm.is_finite()),
			isrc: self.attributes.isrc.filter(|code| !code.trim().is_empty()),
			version: self
				.attributes
				.version
				.filter(|value| !value.trim().is_empty()),
			album_type: self
				.attributes
				.album_type
				.or(self.attributes.legacy_album_type),
			..Default::default()
		};
		let Some(rel) = self.relationships else {
			return result;
		};
		result.genres.extend(rel.genres.names(included));
		result.providers.extend(rel.providers.names(included));
		result.roles.extend(rel.roles.names(included));
		result
			.credits
			.extend(rel.credits.resolve(included).filter_map(Resource::credit));
		if let Some(album) = rel.albums.resolve(included).next() {
			result.release_date = album.attributes.release_date.clone();
			if let Some(links) = &album.relationships {
				result
					.album_artists
					.extend(links.artists.resolve(included).filter_map(|artist| {
						Some((Arc::clone(&artist.id), Arc::clone(artist.name()?)))
					}));
			}
		}
		if self.kind == ResourceType::Albums && !rel.items.data.is_empty() {
			result.track_ids.reserve(rel.items.data.len());
			for item in &rel.items.data {
				if item.kind == ResourceType::Tracks
					&& !item.id.starts_with('+')
					&& let Ok(id) = item.id.parse::<i64>()
					&& id > 0
				{
					result.track_ids.push(id);
				}
			}
			let derive_genres = result.genres.is_empty();
			let derive_moods = result.moods.is_empty();
			let mut counts = HashMap::<&str, usize>::new();
			for item in rel.items.resolve(included) {
				if derive_moods && item.kind == ResourceType::Tracks {
					for tag in &item.attributes.tone_tags {
						if !tag.trim().is_empty()
							&& !result.moods.iter().any(|m| m.eq_ignore_ascii_case(tag))
						{
							result.moods.push(Arc::clone(tag));
						}
					}
				}
				if derive_genres && let Some(links) = &item.relationships {
					for name in links.genres.resolve(included).filter_map(Resource::name) {
						let count = counts.entry(name).or_default();
						if *count == 0 {
							result.genres.push(Arc::clone(name));
						}
						*count += 1;
					}
				}
			}
			if derive_genres {
				result
					.genres
					.sort_by_key(|name| std::cmp::Reverse(counts.get(name.as_ref()).copied()));
			}
		}
		result
	}
}

impl Document {
	fn into_metadata(self) -> Vec<(i64, Metadata)> {
		let included = self
			.included
			.iter()
			.map(|item| ((item.kind, item.id.as_ref()), item))
			.collect();
		self.data
			.into_iter()
			.filter_map(|item| Some((item.id.parse().ok()?, item.metadata(&included))))
			.collect()
	}
}

pub(super) fn catalog_filter(ids: &[i64]) -> Result<StackStr<{ BATCH_SIZE * 20 }>, TidalError> {
	if ids.len() > BATCH_SIZE || ids.iter().any(|id| *id <= 0) {
		return Err(TidalError::Unexpected("Invalid catalog ID batch".into()));
	}
	let mut filter = StackStr::<{ BATCH_SIZE * 20 }>::new();
	for (i, &id) in ids.iter().enumerate() {
		if i != 0 {
			filter.push_str(",");
		}
		filter.push_i64(id);
	}
	Ok(filter)
}

#[derive(Deserialize)]
struct DurationDocument {
	data: Vec<DurationTrack>,
}

#[derive(Deserialize)]
struct DurationTrack {
	#[serde(default, deserialize_with = "duration_track_id")]
	id: i64,
	attributes: Option<DurationAttributes>,
}

#[derive(Deserialize)]
struct DurationAttributes {
	#[serde(default, deserialize_with = "duration_seconds")]
	duration: i64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TextField<'a> {
	Text(#[serde(borrow)] std::borrow::Cow<'a, str>),
	Other(serde::de::IgnoredAny),
}

fn duration_track_id<'de, D: serde::Deserializer<'de>>(de: D) -> Result<i64, D::Error> {
	Ok(match TextField::deserialize(de)? {
		TextField::Text(value) if value.as_bytes().iter().all(u8::is_ascii_digit) => {
			value.parse().unwrap_or_default()
		}
		_ => 0,
	})
}

fn duration_seconds<'de, D: serde::Deserializer<'de>>(de: D) -> Result<i64, D::Error> {
	Ok(match TextField::deserialize(de)? {
		TextField::Text(value) => TidalApi::playlist_duration(&value).unwrap_or_default(),
		TextField::Other(_) => 0,
	})
}

impl TidalApi {
	pub fn observe_catalog_cache(&self, hits: u64, misses: u64, entries: u64) {
		self.session.observe_catalog_cache(hits, misses, entries);
	}

	pub fn catalog_country(&self) -> Arc<str> {
		self.session.country_code_arc()
	}

	pub async fn track_durations(&self, ids: &[i64]) -> Result<Vec<(i64, i64)>, TidalError> {
		if ids.is_empty() {
			return Ok(Vec::new());
		}
		let filter = catalog_filter(ids)?;
		let response = self
			.session
			.request::<DurationDocument>(
				Method::GET,
				"/tracks",
				Some(&[("filter[id]", filter.as_str())]),
				None,
				ApiVersion::OpenApi,
			)
			.await?;
		Ok(response
			.data
			.into_iter()
			.filter_map(|track| {
				let seconds = track.attributes?.duration;
				(seconds > 0 && ids.contains(&track.id)).then_some((track.id, seconds))
			})
			.collect())
	}

	pub async fn catalog_metadata(
		&self,
		kind: Kind,
		ids: &[i64],
	) -> Result<Vec<(i64, Metadata)>, TidalError> {
		if ids.is_empty() {
			return Ok(Vec::new());
		}
		let filter = catalog_filter(ids)?;
		let (path, include) = match kind {
			Kind::Track => ("/tracks", "genres,albums.artists,credits"),
			Kind::Album => ("/albums", "genres,providers,items.genres"),
			Kind::Artist => ("/artists", "roles"),
		};
		let query = [
			("filter[id]", filter.as_str()),
			("include", include),
			("includeLinkage", "credits.artist"),
		];
		let len = if kind == Kind::Track { 3 } else { 2 };
		self.session
			.request::<Document>(
				Method::GET,
				path,
				Some(&query[..len]),
				None,
				ApiVersion::OpenApi,
			)
			.await
			.map(Document::into_metadata)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[tokio::test]
	async fn duration_lookup_only_returns_requested_tracks_with_positive_durations() {
		use super::super::tests::browsing_api;
		use crate::session::test_http::{MockRequest, MockResponse, MockServer};

		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/tracks?"));
			assert!(
				req.path
					.contains("filter%5Bid%5D=1%2C2%2C3%2C4%2C5%2C6%2C7%2C8")
			);
			assert!(!req.path.contains("include"));
			MockResponse::json(
				200,
				r#"{"data":[
				{"id":"8","attributes":{"duration":"PT1H2M3S","bpm":"unused"}},
				{"id":"7","attributes":{"duration":"PT0S"}},
				{"id":"6","attributes":{"duration":"PT-1S"}},
				{"id":"5","attributes":{"duration":"invalid"}},
				{"id":"4","attributes":{"duration":17}},
				{"id":"3","attributes":{}},
				{"id":"2"},
				{"id":"1","attributes":{"duration":"PT1M15.75S"}},
				{"id":"0","attributes":{"duration":"PT10S"}},
				{"id":"9","attributes":{"duration":"PT10S"}},
				{"id":"bad","attributes":{"duration":"PT10S"}},
				{"id":"+2","attributes":{"duration":"PT10S"}},
				{"id":"2","attributes":{"duration":"PT10.badS"}},
				{"attributes":{"duration":"PT10S"}}
			]}"#,
			)
		})
		.await;
		let api = browsing_api(&server, "US");
		let rows = api
			.track_durations(&[1, 2, 3, 4, 5, 6, 7, 8])
			.await
			.expect("durations");
		assert_eq!(rows, [(8, 3723), (1, 75)]);
		assert!(
			api.track_durations(&[])
				.await
				.expect("empty batch")
				.is_empty()
		);
		assert!(api.track_durations(&[0]).await.is_err());
		assert!(api.track_durations(&[1; BATCH_SIZE + 1]).await.is_err());
	}

	#[test]
	fn catalog_resolves_links_by_type_and_id_instead_of_response_order() {
		let doc: Document = serde_json::from_value(json!({
			"data": [
				{"id":"7","type":"tracks","relationships":{
					"genres":{"data":[{"type":"genres","id":"3"}]},
					"albums":{"data":[{"type":"albums","id":"3"}]},
					"credits":{"data":[{"type":"credits","id":"other-id"},{"type":"credits","id":"missing"}]}
				},"attributes":{"toneTags":["Bright"]}},
				{"id":"8","type":"tracks"}
			],
			"included":[
				{"id":"3","type":"artists","attributes":{"name":"Band"}},
				{"id":"3","type":"genres","attributes":{"genreName":"Rock"}},
				{"id":"other-id","type":"credits","attributes":{"name":"Author","role":"Writer"},
					"relationships":{"artist":{"data":{"type":"artists","id":"5"}}}},
				{"id":"3","type":"albums","attributes":{"releaseDate":"2012-05-11"},
					"relationships":{"artists":{"data":[{"type":"artists","id":"3"}]}}}
			]
		}))
		.expect("track document");
		let items = doc.into_metadata();
		let [(7, song), (8, empty)] = items.as_slice() else {
			panic!("expected both tracks")
		};
		assert_eq!(song.genres[0].as_ref(), "Rock");
		assert_eq!(song.moods[0].as_ref(), "Bright");
		assert_eq!(song.album_artists[0].1.as_ref(), "Band");
		assert_eq!(song.release_date.as_deref(), Some("2012-05-11"));
		assert_eq!(song.credits.len(), 1);
		assert_eq!(song.credits[0].artist_id.as_deref(), Some("5"));
		assert!(empty.genres.is_empty());
	}

	#[test]
	fn track_attributes_survive_without_relationships() -> Result<(), serde_json::Error> {
		let doc: Document = serde_json::from_value(json!({
			"data": [
				{"id":"4","type":"tracks","attributes":{
					"bpm":119.75,"isrc":"TEST0001","version":"Live"
				}},
				{"id":"5","type":"tracks","attributes":{"bpm":0,"isrc":" ","version":""}}
			]
		}))?;
		let items = doc.into_metadata();
		let song = &items[0].1;
		assert_eq!(song.bpm, Some(119.75));
		assert_eq!(song.isrc.as_deref(), Some("TEST0001"));
		assert_eq!(song.version.as_deref(), Some("Live"));
		let empty = &items[1].1;
		assert!(empty.bpm.is_none() && empty.isrc.is_none() && empty.version.is_none());
		Ok(())
	}

	#[test]
	fn album_track_hints_preserve_order_and_duplicates_without_included_resources()
	-> Result<(), serde_json::Error> {
		let doc: Document = serde_json::from_value(json!({
			"data": [
				{"id":"7","type":"albums","relationships":{"items":{"data":[
					{"type":"tracks","id":"42"},
					{"type":"videos","id":"12"},
					{"type":"tracks","id":"bad"},
					{"type":"tracks","id":"0"},
					{"type":"tracks","id":"-9"},
					{"type":"tracks","id":"+9"},
					{"type":"tracks","id":"9223372036854775808"},
					{"type":"tracks","id":"5"},
					{"type":"tracks","id":"42"}
				]}}},
				{"id":"8","type":"tracks","relationships":{
					"items":{"data":[{"type":"tracks","id":"1"}]}
				}},
				{"id":"9","type":"albums"}
			]
		}))?;
		let items = doc.into_metadata();
		assert_eq!(items[0].1.track_ids, [42, 5, 42]);
		assert!(items[1].1.track_ids.is_empty());
		assert!(items[2].1.track_ids.is_empty());
		Ok(())
	}

	#[test]
	fn album_retains_its_genres_and_shares_unique_track_moods() -> Result<(), serde_json::Error> {
		let doc: Document = serde_json::from_value(json!({
			"data": [
				{"id":"7","type":"albums",
					"attributes":{"albumType":"EP","type":"ALBUM","version":"Deluxe"},
					"relationships":{
						"genres":{"data":[{"type":"genres","id":"a"}]},
						"items":{"data":[{"type":"tracks","id":"1"},{"type":"tracks","id":"2"}]}
					}
				},
				{"id":"8","type":"albums","attributes":{"type":"SINGLE"}}
			],
			"included":[
				{"id":"1","type":"tracks","attributes":{"toneTags":["Bright"," "]}},
				{"id":"2","type":"tracks","attributes":{"toneTags":["bright","Warm"]},
					"relationships":{"genres":{"data":[{"type":"genres","id":"b"}]}}},
				{"id":"a","type":"genres","attributes":{"genreName":"Pop"}},
				{"id":"b","type":"genres","attributes":{"genreName":"Rock"}}
			]
		}))?;
		let tag = Arc::clone(&doc.included[0].attributes.tone_tags[0]);
		let items = doc.into_metadata();
		let album = &items[0].1;
		assert_eq!(album.version.as_deref(), Some("Deluxe"));
		assert_eq!(album.album_type.as_deref(), Some("EP"));
		assert_eq!(album.genres.len(), 1);
		assert_eq!(album.genres[0].as_ref(), "Pop");
		assert_eq!(album.moods.len(), 2);
		assert!(Arc::ptr_eq(&album.moods[0], &tag));
		assert_eq!(album.moods[1].as_ref(), "Warm");
		assert_eq!(items[1].1.album_type.as_deref(), Some("SINGLE"));
		Ok(())
	}

	#[test]
	fn album_falls_back_to_track_genres_in_frequency_order() {
		let doc: Document = serde_json::from_value(json!({
			"data": [
				{"id":"7","type":"albums","relationships":{
					"items":{"data":[{"type":"tracks","id":"1"},{"type":"tracks","id":"2"}]},
					"providers":{"data":[{"type":"providers","id":"9"}]}
				}}
			],
			"included":[
				{"id":"1","type":"tracks","relationships":{"genres":{
					"data":[{"type":"genres","id":"a"},{"type":"genres","id":"b"}]}}},
				{"id":"2","type":"tracks","relationships":{"genres":{
					"data":[{"type":"genres","id":"b"}]}}},
				{"id":"a","type":"genres","attributes":{"genreName":"Pop"}},
				{"id":"b","type":"genres","attributes":{"genreName":"Rock"}},
				{"id":"9","type":"providers","attributes":{"name":"Music Co."}}
			]
		}))
		.expect("album document");
		let items = doc.into_metadata();
		let album = &items[0].1;
		assert_eq!(album.genres.len(), 2);
		assert_eq!(album.genres[0].as_ref(), "Rock");
		assert_eq!(album.providers[0].as_ref(), "Music Co.");
	}
}
