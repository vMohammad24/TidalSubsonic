use super::TidalApi;
use crate::error::TidalError;
use crate::session::ApiVersion;
use crate::stack_buf::StackStr;
use reqwest::Method;
use serde::{Deserialize, Serialize};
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

#[derive(Debug, Deserialize, Serialize)]
pub struct Credit {
	pub name: Arc<str>,
	pub role: Arc<str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artist_id: Option<Arc<str>>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Metadata {
	#[serde(skip_serializing)]
	pub track_ids: Vec<i64>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub genres: Vec<Arc<str>>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub providers: Vec<Arc<str>>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub roles: Vec<Arc<str>>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub moods: Vec<Arc<str>>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub album_artists: Vec<(Arc<str>, Arc<str>)>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub credits: Vec<Credit>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub release_date: Option<Arc<str>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub created_at: Option<Arc<str>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bpm: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub isrc: Option<Arc<str>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub version: Option<Arc<str>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album_type: Option<Arc<str>>,
}

#[derive(Deserialize)]
struct Document<T = Resource> {
	data: Vec<T>,
	#[serde(default)]
	included: Vec<Resource>,
}

#[derive(Deserialize)]
struct SearchRoot {
	#[serde(rename = "type")]
	kind: ResourceType,
	#[serde(default)]
	relationships: SearchSections,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SearchSections {
	tracks: Collection,
	albums: Collection,
	artists: Collection,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "camelCase")]
enum ResourceType {
	SearchResults,
	Albums,
	Tracks,
	Videos,
	Artists,
	ArtistRoles,
	Genres,
	Credits,
	Providers,
	#[default]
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

#[derive(Default, Deserialize)]
#[serde(default)]
struct Link {
	id: Arc<str>,
	#[serde(rename = "type")]
	kind: ResourceType,
}

#[derive(Default, Deserialize)]
#[serde(from = "LinkPage")]
struct Collection {
	data: Vec<Link>,
	complete: bool,
}

#[derive(Deserialize)]
struct LinkPage {
	data: Option<Vec<Link>>,
	links: Option<crate::models::PlaylistLinks>,
	#[serde(default)]
	meta: super::pagination::Meta,
}

impl From<LinkPage> for Collection {
	fn from(page: LinkPage) -> Self {
		page.collection(false)
	}
}

impl LinkPage {
	fn collection(self, first_page: bool) -> Collection {
		let Some(data) = self.data else {
			return Collection::default();
		};
		let cursor = self.links.map_or(Ok(None), |links| links.cursor());
		let total = self.meta.total;
		let complete = (matches!(cursor, Ok(None))
			&& total.is_none_or(|n| usize::try_from(n) == Ok(data.len())))
			|| (first_page
				&& cursor.is_ok()
				&& data.len() == BATCH_SIZE
				&& total.is_none_or(|n| n > BATCH_SIZE as i32));
		Collection { data, complete }
	}
}

fn catalog_page<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Collection, D::Error> {
	Ok(LinkPage::deserialize(d)?.collection(true))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ArtistLink {
	data: CreditArtist,
}

#[derive(Default, Deserialize)]
#[serde(from = "Option<Link>")]
enum CreditArtist {
	#[default]
	Missing,
	Unlinked,
	Linked(Link),
}

impl From<Option<Link>> for CreditArtist {
	fn from(link: Option<Link>) -> Self {
		link.map_or(Self::Unlinked, Self::Linked)
	}
}

fn numeric_id(id: &str) -> Option<i64> {
	if !id.as_bytes().iter().all(u8::is_ascii_digit) {
		return None;
	}
	id.parse().ok().filter(|id| *id > 0)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Relationships {
	genres: Collection,
	providers: Collection,
	roles: Collection,
	#[serde(default, deserialize_with = "catalog_page")]
	items: Collection,
	#[serde(default, deserialize_with = "catalog_page")]
	credits: Collection,
	albums: Collection,
	artists: Collection,
	artist: ArtistLink,
}

type Included<'a> = HashMap<(ResourceType, &'a str), &'a Resource>;

fn index(resources: &[Resource]) -> Included<'_> {
	resources
		.iter()
		.map(|item| ((item.kind, item.id.as_ref()), item))
		.collect()
}

impl Collection {
	fn all(&self, included: &Included<'_>, valid: impl Fn(&Resource) -> bool) -> bool {
		self.complete
			&& self.data.iter().all(|link| {
				!link.id.trim().is_empty()
					&& included
						.get(&(link.kind, link.id.as_ref()))
						.is_some_and(|item| valid(item))
			})
	}

	fn named(&self, included: &Included<'_>, kind: ResourceType) -> bool {
		self.all(included, |item| item.kind == kind && item.has_name())
	}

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
	fn has_name(&self) -> bool {
		self.name().is_some_and(|name| !name.trim().is_empty())
	}

	fn credit_ready(&self) -> bool {
		let Some(rel) = &self.relationships else {
			return false;
		};
		self.kind == ResourceType::Credits
			&& self.has_name()
			&& self
				.attributes
				.role
				.as_ref()
				.is_some_and(|role| !role.trim().is_empty())
			&& match &rel.artist.data {
				CreditArtist::Missing => false,
				CreditArtist::Unlinked => true,
				CreditArtist::Linked(link) => {
					link.kind == ResourceType::Artists && numeric_id(&link.id).is_some()
				}
			}
	}

	fn album_artists_ready(&self, included: &Included<'_>) -> bool {
		let Some(rel) = &self.relationships else {
			return false;
		};
		self.kind == ResourceType::Albums
			&& numeric_id(&self.id).is_some()
			&& !rel.artists.data.is_empty()
			&& rel.artists.all(included, |artist| {
				artist.kind == ResourceType::Artists
					&& numeric_id(&artist.id).is_some()
					&& artist.has_name()
			})
	}

	fn search_ready(&self, included: &Included<'_>) -> bool {
		let Some(rel) = &self.relationships else {
			return false;
		};
		match self.kind {
			ResourceType::Tracks => {
				self.attributes
					.created_at
					.as_ref()
					.is_some_and(|date| !date.trim().is_empty())
					&& rel.genres.named(included, ResourceType::Genres)
					&& rel.credits.all(included, Resource::credit_ready)
					&& !rel.albums.data.is_empty()
					&& rel
						.albums
						.all(included, |album| album.album_artists_ready(included))
			}
			ResourceType::Albums => {
				rel.genres.named(included, ResourceType::Genres)
					&& rel.providers.named(included, ResourceType::Providers)
					&& rel.items.all(included, |item| {
						matches!(item.kind, ResourceType::Tracks | ResourceType::Videos)
							&& numeric_id(&item.id).is_some()
							&& item
								.relationships
								.as_ref()
								.is_some_and(|r| r.genres.named(included, ResourceType::Genres))
					})
			}
			ResourceType::Artists => rel.roles.named(included, ResourceType::ArtistRoles),
			_ => false,
		}
	}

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
			.and_then(|rel| match &rel.artist.data {
				CreditArtist::Linked(artist)
					if artist.kind == ResourceType::Artists && !artist.id.is_empty() =>
				{
					Some(Arc::clone(&artist.id))
				}
				_ => None,
			});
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
					&& let Some(id) = numeric_id(&item.id)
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
	fn into_metadata(self, kind: Kind, ids: &[i64]) -> Vec<(i64, Metadata)> {
		let expected = match kind {
			Kind::Track => ResourceType::Tracks,
			Kind::Album => ResourceType::Albums,
			Kind::Artist => ResourceType::Artists,
		};
		let included = index(&self.included);
		self.data
			.into_iter()
			.filter(|item| item.kind == expected)
			.filter_map(|item| {
				let id = numeric_id(&item.id)?;
				ids.contains(&id).then(|| (id, item.metadata(&included)))
			})
			.collect()
	}
}

impl Document<SearchRoot> {
	fn search(mut self, kind: Kind, mixed: bool) -> [Vec<(i64, Metadata)>; 3] {
		let [root] = self.data.as_slice() else {
			return Default::default();
		};
		if root.kind != ResourceType::SearchResults {
			return Default::default();
		}
		let mut primary = self
			.included
			.extract_if(.., |item| match item.kind {
				ResourceType::Tracks => kind == Kind::Track,
				ResourceType::Albums => kind == Kind::Album,
				ResourceType::Artists => kind == Kind::Artist || (mixed && kind == Kind::Album),
				_ => false,
			})
			.collect::<Vec<_>>();
		let included = index(&self.included);
		let rel = &root.relationships;
		[
			(ResourceType::Tracks, &rel.tracks),
			(ResourceType::Albums, &rel.albums),
			(ResourceType::Artists, &rel.artists),
		]
		.map(|(expected, links)| {
			links
				.data
				.iter()
				.take(BATCH_SIZE)
				.filter_map(|link| {
					if link.kind != expected {
						return None;
					}
					let id = numeric_id(&link.id)?;
					let pos = primary
						.iter()
						.position(|r| r.kind == expected && r.id == link.id)?;
					let item = primary.swap_remove(pos);
					item.search_ready(&included)
						.then(|| (id, item.metadata(&included)))
				})
				.collect()
		})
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

	pub async fn search_metadata(
		&self,
		query: &str,
		kind: Kind,
		mixed: bool,
	) -> Result<[Vec<(i64, Metadata)>; 3], TidalError> {
		let include = match (kind, mixed) {
			(Kind::Track, true) => {
				"tracks.genres,tracks.credits,tracks.albums.artists,artists,albums"
			}
			(Kind::Track, false) => "tracks.genres,tracks.credits,tracks.albums.artists",
			(Kind::Album, true) => {
				"artists.roles,albums.genres,albums.providers,albums.items.genres,tracks"
			}
			(Kind::Album, false) => "albums.genres,albums.providers,albums.items.genres",
			(Kind::Artist, true) => "artists.roles,tracks,albums",
			(Kind::Artist, false) => "artists.roles",
		};
		let params = [
			("filter[query]", query),
			("include", include),
			("includeLinkage", "tracks.credits.artist"),
		];
		let count = if kind == Kind::Track { 3 } else { 2 };
		self.session
			.request::<Document<SearchRoot>>(
				Method::GET,
				"/searchResults",
				Some(&params[..count]),
				None,
				ApiVersion::OpenApi,
			)
			.await
			.map(|doc| doc.search(kind, mixed))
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
			.map(|doc| doc.into_metadata(kind, ids))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[tokio::test]
	async fn search_tracks_use_primary_links_and_keep_nested_credit_ids() -> Result<(), TidalError>
	{
		use super::super::tests::browsing_api;
		use crate::session::test_http::{MockRequest, MockResponse, MockServer};

		let server = MockServer::start(|req: MockRequest| async move {
			assert!(req.path.starts_with("/searchResults?"));
			assert!(req.path.contains("filter%5Bquery%5D=one%26two"));
			assert!(req.path.contains(
				"include=tracks.genres%2Ctracks.credits%2Ctracks.albums.artists%2Cartists%2Calbums"
			));
			assert!(req.path.contains("includeLinkage=tracks.credits.artist"));
			MockResponse::json(
				200,
				r#"{
				"data":[{"type":"searchResults","id":"r","relationships":{
					"tracks":{"data":[
						{"type":"tracks","id":"3"},
						{"type":"tracks","id":"4"},
						{"type":"tracks","id":"5"}
					]},
					"albums":{"data":[{"type":"albums","id":"3"}]}
				}}],
				"included":[
					{"type":"tracks","id":"4","relationships":{
						"albums":{"data":[{"type":"albums","id":"404"}]}
					}},
					{"type":"tracks","id":"3",
					 "attributes":{"bpm":110,"createdAt":"2020-01-01T00:00:00Z"},"relationships":{
						"genres":{"data":[]},
						"albums":{"data":[{"type":"albums","id":"3"}]},
						"credits":{"data":[{"type":"credits","id":"c"}]}
					}},
					{"type":"albums","id":"3","attributes":{"releaseDate":"2020-02-01"},
					 "relationships":{"artists":{"data":[{"type":"artists","id":"8"}]}}},
					{"type":"artists","id":"8","attributes":{"name":"Band"}},
					{"type":"credits","id":"c","attributes":{"name":"Writer","role":"Composer"},
					 "relationships":{"artist":{"data":{"type":"artists","id":"9"}}}}
				]
			}"#,
			)
		})
		.await;
		let [tracks, albums, artists] = browsing_api(&server, "US")
			.search_metadata("one&two", Kind::Track, true)
			.await?;
		assert!(albums.is_empty() && artists.is_empty());
		assert_eq!(tracks.len(), 1);
		assert_eq!(tracks[0].0, 3);
		let fields = &tracks[0].1;
		assert_eq!(fields.bpm, Some(110.0));
		assert_eq!(fields.created_at.as_deref(), Some("2020-01-01T00:00:00Z"));
		assert_eq!(fields.release_date.as_deref(), Some("2020-02-01"));
		assert_eq!(fields.album_artists[0].0.as_ref(), "8");
		assert_eq!(fields.album_artists[0].1.as_ref(), "Band");
		assert_eq!(fields.credits[0].name.as_ref(), "Writer");
		assert_eq!(fields.credits[0].role.as_ref(), "Composer");
		assert_eq!(fields.credits[0].artist_id.as_deref(), Some("9"));
		Ok(())
	}

	#[test]
	fn search_previews_require_linked_fields_but_allow_an_uncredited_artist()
	-> Result<(), serde_json::Error> {
		let sample = json!({
			"data":[{"type":"searchResults","relationships":{"tracks":{"data":[
				{"type":"tracks","id":"1"}
			]}}}],
			"included":[
				{"type":"tracks","id":"1","attributes":{"createdAt":"2020-01-01T00:00:00Z"},
				 "relationships":{
					"genres":{"data":[]},
					"credits":{"data":[{"type":"credits","id":"c"}]},
					"albums":{"data":[{"type":"albums","id":"2"}]}
				}},
				{"type":"credits","id":"c","attributes":{"name":"A","role":"Writer"},
				 "relationships":{"artist":{"data":null}}},
				{"type":"albums","id":"2","relationships":{
					"artists":{"data":[{"type":"artists","id":"3"}]}
				}},
				{"type":"artists","id":"3","attributes":{"name":"Band"}}
			]
		});
		let preview = |value| {
			serde_json::from_value::<Document<SearchRoot>>(value)
				.map(|doc| doc.search(Kind::Track, false))
		};
		let [tracks, _, _] = preview(sample.clone())?;
		assert_eq!(tracks[0].1.credits[0].artist_id, None);
		for (path, invalid) in [
			("/included/0/attributes", json!({})),
			("/included/0/relationships/genres", json!({})),
			("/included/0/relationships/credits", json!({"data":null})),
			("/included/1/attributes/name", json!(" ")),
			("/included/1/attributes/role", json!(null)),
			("/included/1/relationships/artist", json!({})),
			(
				"/included/1/relationships/artist/data",
				json!({"type":"artists"}),
			),
			(
				"/included/1/relationships/artist/data",
				json!({"type":"albums","id":"2"}),
			),
			("/included/2/relationships/artists/data", json!([])),
			("/included/3/attributes/name", json!(null)),
		] {
			let mut value = sample.clone();
			*value.pointer_mut(path).expect("fixture field") = invalid;
			assert!(preview(value)?[0].is_empty(), "{path}");
		}
		Ok(())
	}

	#[test]
	fn only_full_credit_and_album_item_pages_match_the_catalog_window()
	-> Result<(), serde_json::Error> {
		let page = |kind: &str, count: usize, total: Option<usize>| {
			let data = (1..=count)
				.map(|id| json!({"type":kind,"id":id.to_string()}))
				.collect::<Vec<_>>();
			json!({"data":data,"links":{"meta":{"nextCursor":"next"}},"meta":{"total":total}})
		};
		for (len, total, valid) in [
			(20, Some(25), true),
			(20, None, true),
			(19, Some(25), false),
			(21, Some(25), false),
			(20, Some(19), false),
			(20, Some(20), false),
		] {
			let rel: Relationships = serde_json::from_value(json!({
				"credits":page("credits", len, total),
				"items":page("tracks", len, total),
				"roles":page("artistRoles", len, total),
			}))?;
			assert_eq!(rel.credits.complete, valid);
			assert_eq!(rel.items.complete, valid);
			assert!(!rel.roles.complete);
			assert!(!rel.credits.all(&Included::new(), Resource::credit_ready));
		}
		Ok(())
	}

	#[test]
	fn search_skips_unresolved_or_partial_artist_roles() -> Result<(), serde_json::Error> {
		let role = json!({"type":"artistRoles","id":"-1"});
		let links = (1..=7)
			.map(|id| json!({"type":"artists","id":id.to_string()}))
			.collect::<Vec<_>>();
		let doc: Document<SearchRoot> = serde_json::from_value(json!({
			"data":[{"type":"searchResults","relationships":{"artists":{"data":links}}}],
			"included":[
				{"type":"artists","id":"1","relationships":{}},
				{"type":"artists","id":"2","relationships":{"roles":{"data":[]}}},
				{"type":"artists","id":"3","relationships":{"roles":{
					"data":[role],"links":{"meta":{"nextCursor":"abc"}}
				}}},
				{"type":"artists","id":"4","relationships":{"roles":{
					"data":[role],"meta":{"totalNumberOfItems":2}
				}}},
				{"type":"artists","id":"5","relationships":{"roles":{"data":[role]}}},
				{"type":"artists","id":"6","relationships":{"roles":{
					"data":[{"type":"artistRoles","id":"-2"}]
				}}},
				{"type":"artists","id":"7","relationships":{"roles":{
					"data":[{"type":"genres","id":"-1"}]
				}}},
				{"type":"artistRoles","id":"-1","attributes":{"name":"Producer"}},
				{"type":"artistRoles","id":"-2","attributes":{"name":" "}},
				{"type":"genres","id":"-1","attributes":{"name":"Rock"}}
			]
		}))?;
		let [_, _, artists] = doc.search(Kind::Artist, false);
		assert!(artists.iter().map(|r| r.0).eq([2, 5]));
		assert!(artists[0].1.roles.is_empty());
		assert_eq!(artists[1].1.roles[0].as_ref(), "Producer");
		Ok(())
	}

	#[test]
	fn catalog_only_accepts_requested_ids_of_the_requested_type() -> Result<(), serde_json::Error> {
		let doc: Document = serde_json::from_value(json!({"data":[
			{"type":"albums","id":"2"},
			{"type":"artists","id":"2"},
			{"type":"tracks","id":"+2"},
			{"type":"tracks","id":"3"},
			{"type":"tracks","id":"2","attributes":{"bpm":104}}
		]}))?;
		let rows = doc.into_metadata(Kind::Track, &[2]);
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].1.bpm, Some(104.0));
		Ok(())
	}

	#[test]
	fn mixed_albums_derive_fields_from_items_but_only_return_primary_albums_and_artists()
	-> Result<(), serde_json::Error> {
		let sample = json!({
			"data":[{"type":"searchResults","id":"r","relationships":{
				"albums":{"data":[{"type":"albums","id":"1"}]},
				"tracks":{"data":[{"type":"tracks","id":"7"}]},
				"artists":{"data":[{"type":"artists","id":"1"}]}
			}}],
			"included":[
				{"type":"albums","id":"2","relationships":{}},
				{"type":"albums","id":"1","relationships":{
					"genres":{"data":[]},
					"items":{"data":[{"type":"tracks","id":"7"}],"meta":{"total":1}},
					"providers":{"data":[{"type":"providers","id":"1"}]}
				}},
				{"type":"tracks","id":"7","attributes":{"toneTags":["Warm"]},"relationships":{
					"genres":{"data":[{"type":"genres","id":"1"}]}
				}},
				{"type":"genres","id":"1","attributes":{"genreName":"Soul"}},
				{"type":"providers","id":"1","attributes":{"name":"Label"}},
				{"type":"artists","id":"9","relationships":{}},
				{"type":"artists","id":"1","relationships":{
					"roles":{"data":[{"type":"artistRoles","id":"1"}]}
				}},
				{"type":"artistRoles","id":"1","attributes":{"name":"Producer"}}
			]
		});
		for (path, invalid) in [
			("/included/1/relationships/genres", json!({})),
			("/included/1/relationships/items/meta", json!({"total":2})),
			("/included/2/relationships", json!({})),
			("/included/3/attributes", json!({})),
			("/included/4/attributes/name", json!(" ")),
		] {
			let mut value = sample.clone();
			*value.pointer_mut(path).expect("fixture field") = invalid;
			let doc: Document<SearchRoot> = serde_json::from_value(value)?;
			let [_, albums, artists] = doc.search(Kind::Album, true);
			assert!(albums.is_empty(), "{path}");
			assert_eq!(artists.len(), 1);
		}
		let doc: Document<SearchRoot> = serde_json::from_value(sample)?;
		let [tracks, albums, artists] = doc.search(Kind::Album, true);
		assert!(tracks.is_empty());
		assert_eq!(albums.len(), 1);
		assert_eq!(albums[0].0, 1);
		assert_eq!(albums[0].1.track_ids, [7]);
		assert_eq!(albums[0].1.genres[0].as_ref(), "Soul");
		assert_eq!(albums[0].1.providers[0].as_ref(), "Label");
		assert_eq!(albums[0].1.moods[0].as_ref(), "Warm");
		assert_eq!(artists.len(), 1);
		assert_eq!(artists[0].0, 1);
		assert_eq!(artists[0].1.roles[0].as_ref(), "Producer");
		Ok(())
	}

	#[test]
	fn search_metadata_stops_at_the_first_page_in_primary_order() -> Result<(), serde_json::Error> {
		let links = (1..=21)
			.map(|id| {
				json!({
					"type":"artists","id":id.to_string(),"relationships":{"roles":{"data":[]}}
				})
			})
			.collect::<Vec<_>>();
		let doc: Document<SearchRoot> = serde_json::from_value(json!({
			"data":[{"type":"searchResults","relationships":{"artists":{"data":links}}}],
			"included":links.iter().rev().collect::<Vec<_>>()
		}))?;
		let [tracks, albums, artists] = doc.search(Kind::Artist, false);
		assert!(tracks.is_empty() && albums.is_empty());
		assert!(artists.iter().map(|r| r.0).eq(1..=20));
		Ok(())
	}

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
		let items = doc.into_metadata(Kind::Track, &[7, 8]);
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
		let items = doc.into_metadata(Kind::Track, &[4, 5]);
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
		let items = doc.into_metadata(Kind::Album, &[7, 8, 9]);
		assert_eq!(items.len(), 2);
		assert_eq!(items[0].1.track_ids, [42, 5, 42]);
		assert_eq!(items[1].0, 9);
		assert!(items[1].1.track_ids.is_empty());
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
		let items = doc.into_metadata(Kind::Album, &[7, 8]);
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
		let items = doc.into_metadata(Kind::Album, &[7]);
		let album = &items[0].1;
		assert_eq!(album.genres.len(), 2);
		assert_eq!(album.genres[0].as_ref(), "Rock");
		assert_eq!(album.providers[0].as_ref(), "Music Co.");
	}
}
