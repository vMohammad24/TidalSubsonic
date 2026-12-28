use super::TidalApi;
use super::catalog::{Credit, Metadata, TrackMetadataSink};
use crate::error::TidalError;
use crate::models::{
	Album, Artist, Creator, MediaMetadata, Playlist, Track, TrackContributor, Video,
};
use crate::session::ApiVersion;
use crate::stack_buf::IntBuf;
use serde::{Deserialize, Deserializer};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

pub(super) const ALBUM_INCLUDE: &str = "artists,coverArt,genres";
pub(super) const TRACK_INCLUDE: &str = "artists,albums.artists,albums.coverArt,genres,credits";
pub(super) const ARTIST_INCLUDE: &str = "profileArt,roles";
pub(super) const ALBUM_DETAILS: &str = "artists.profileArt,coverArt,genres";
pub(super) const ALBUM_TRACK_DETAILS: &str =
	"artists.profileArt,coverArt,genres,items.genres,items.credits";
pub(super) const TRACK_DETAILS: &str =
	"artists.profileArt,albums.artists.profileArt,albums.coverArt,genres,credits";

pub(super) trait CatalogEntity: serde::de::DeserializeOwned {
	fn id(&self) -> i64;
}

impl CatalogEntity for Track {
	fn id(&self) -> i64 {
		self.id
	}
}
impl CatalogEntity for Album {
	fn id(&self) -> i64 {
		self.id
	}
}
impl CatalogEntity for Artist {
	fn id(&self) -> i64 {
		self.id
	}
}

impl TidalApi {
	pub(super) async fn open_entity<T: CatalogEntity>(
		&self,
		path: &str,
		id: i64,
		include: &'static str,
		decode: impl FnOnce(&Index<'_>, Resource) -> Option<T>,
	) -> Result<T, TidalError> {
		self.open_entity_when(path, id, include, std::future::ready(()), decode)
			.await
	}

	pub(super) async fn open_entity_when<T: CatalogEntity>(
		&self,
		path: &str,
		id: i64,
		include: &'static str,
		confirmed: impl Future<Output = ()>,
		decode: impl FnOnce(&Index<'_>, Resource) -> Option<T>,
	) -> Result<T, TidalError> {
		let linkage = match include {
			TRACK_DETAILS => "credits.artist",
			ALBUM_TRACK_DETAILS => "items.credits.artist,items.albums",
			_ => "",
		};
		let params = [("include", include), ("includeLinkage", linkage)];
		let fields = if self.track_metadata.is_some() && !linkage.is_empty() {
			2
		} else {
			1
		};
		let page = self
			.session
			.catalog_get::<Document<Option<Resource>>>(ApiVersion::OpenApi, path, &params[..fields])
			.await;
		confirmed.await;
		match page {
			Ok((doc, pending)) => {
				if let Some(data) = doc.data
					&& data.id.parse::<i64>() == Ok(id)
					&& let Some(entity) = decode(&Index::with_metadata(self, &doc.included), data)
				{
					if let Some(pending) = pending {
						pending.save().await;
					}
					return Ok(entity);
				}
			}
			Err(TidalError::ApiError(405, _)) => {}
			Err(TidalError::ApiError(400 | 422, ref message)) if message.contains("include") => {}
			Err(error) => return Err(error),
		}
		let (entity, pending) = self
			.session
			.catalog_get::<T>(ApiVersion::V1, path, &[])
			.await?;
		if entity.id() != id {
			return Err(TidalError::Unexpected("Mismatched Tidal entity".into()));
		}
		if let Some(pending) = pending {
			pending.save().await;
		}
		Ok(entity)
	}
}

pub(super) fn prefixed(prefix: &str, include: &str) -> String {
	let paths = include.as_bytes().iter().filter(|&&b| b == b',').count() + 1;
	let mut result =
		String::with_capacity(prefix.len() + include.len() + paths * (prefix.len() + 1) + 1);
	result.push_str(prefix);
	for path in include.split(',') {
		result.push(',');
		result.push_str(prefix);
		result.push('.');
		result.push_str(path);
	}
	result
}

#[derive(Deserialize)]
pub(super) struct Document<T> {
	pub data: T,
	#[serde(default)]
	pub included: Vec<Resource>,
	#[serde(default)]
	pub links: super::pagination::Continuation,
	#[serde(default)]
	pub meta: super::pagination::Meta,
}

#[derive(Deserialize)]
pub(super) struct Resource {
	pub id: String,
	#[serde(rename = "type")]
	pub kind: String,
	#[serde(default)]
	attributes: Attributes,
	relationships: Option<Box<Relationships>>,
}

enum Fields<'a> {
	Shared(&'a Attributes),
	Owned(&'a mut Attributes),
}

impl std::ops::Deref for Fields<'_> {
	type Target = Attributes;

	fn deref(&self) -> &Self::Target {
		match self {
			Self::Shared(fields) => fields,
			Self::Owned(fields) => fields,
		}
	}
}

macro_rules! field {
	($source:ident.$key:ident) => {
		match &mut $source {
			Fields::Shared(fields) => fields.$key.clone(),
			Fields::Owned(fields) => fields.$key.take(),
		}
	};
}

impl Fields<'_> {
	fn take_url(&mut self) -> Option<String> {
		match self {
			Fields::Shared(a) => a.url(),
			Fields::Owned(a) => std::mem::take(&mut a.external_links)
				.into_iter()
				.find(Url::sharing)
				.map(|link| link.href),
		}
	}

	fn metadata(&mut self) -> Option<MediaMetadata> {
		let tags = match self {
			Self::Shared(a) => a.media_tags.clone()?,
			Self::Owned(a) => a.media_tags.take()?,
		};
		Some(MediaMetadata { tags: Some(tags) })
	}
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Attributes {
	title: Option<String>,
	#[serde(alias = "genreName")]
	name: Option<String>,
	role: Option<String>,
	#[serde(deserialize_with = "duration")]
	duration: Option<i64>,
	album_type: Option<String>,
	#[serde(rename = "type")]
	legacy_type: Option<String>,
	explicit: Option<bool>,
	version: Option<String>,
	number_of_track_items: Option<i32>,
	number_of_video_items: Option<i32>,
	number_of_items: Option<i32>,
	number_of_volumes: Option<i32>,
	barcode_id: Option<String>,
	release_date: Option<String>,
	copyright: Option<Copyright>,
	bpm: Option<f64>,
	popularity: Option<f64>,
	isrc: Option<String>,
	media_tags: Option<Vec<String>>,
	tone_tags: Vec<Arc<str>>,
	availability: Option<Vec<Usage>>,
	external_links: Vec<Url>,
	#[serde(rename = "files", deserialize_with = "artwork_href")]
	artwork: Option<String>,
	description: Option<String>,
	playlist_type: Option<String>,
	access_type: Option<String>,
	created_at: Option<String>,
	last_modified_at: Option<String>,
}

#[derive(Deserialize)]
enum Usage {
	#[serde(rename = "STREAM")]
	Stream,
	#[serde(other)]
	Other,
}

fn duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
	#[derive(Deserialize)]
	struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

	Ok(Option::<Text<'_>>::deserialize(d)?.and_then(|text| TidalApi::playlist_duration(&text.0)))
}

fn artwork_href<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
	struct First;

	impl<'de> serde::de::Visitor<'de> for First {
		type Value = Option<String>;

		fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			f.write_str("an array of artwork files")
		}

		fn visit_seq<A: serde::de::SeqAccess<'de>>(
			self,
			mut seq: A,
		) -> Result<Self::Value, A::Error> {
			let first = seq.next_element::<Url>()?;
			while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
			Ok(first.map(|url| url.href))
		}
	}

	d.deserialize_seq(First)
}

#[derive(Clone, Deserialize)]
struct Copyright {
	text: String,
}

#[derive(Deserialize)]
struct Url {
	href: String,
	meta: Option<UrlMeta>,
}

#[derive(Deserialize)]
struct UrlMeta {
	#[serde(rename = "type")]
	kind: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Link {
	pub id: String,
	#[serde(rename = "type")]
	pub kind: String,
	#[serde(default)]
	pub meta: LinkMeta,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct LinkMeta {
	pub track_number: i32,
	pub volume_number: i32,
	pub added_at: Option<String>,
	pub item_id: Option<String>,
	pub replacement: Option<Replacement>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "SCREAMING_SNAKE_CASE")]
pub(super) enum Replacement {
	Original,
	NotReplaced,
	Replaced { original: Box<Original> },
}

#[derive(Debug, Deserialize)]
pub(super) struct Original {
	pub id: String,
	#[serde(rename = "type")]
	pub kind: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Links {
	data: Vec<Link>,
}

#[derive(Default, Deserialize)]
struct RoleLinks {
	data: Option<Vec<Link>>,
	#[serde(default, rename = "links", deserialize_with = "continued_roles")]
	continued: bool,
	#[serde(default)]
	meta: super::pagination::Meta,
}

fn continued_roles<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
	Ok(Option::<crate::models::PlaylistLinks>::deserialize(d)?
		.is_some_and(|links| !matches!(links.cursor(), Ok(None))))
}

#[derive(Deserialize)]
struct CreditArtist {
	data: Option<ArtistId>,
}

#[derive(Deserialize)]
struct ArtistId {
	id: Arc<str>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Relationships {
	artist: Option<CreditArtist>,
	artists: Links,
	albums: Links,
	cover_art: Links,
	profile_art: Links,
	credits: Links,
	genres: Links,
	roles: RoleLinks,
	owners: Links,
	owner_profiles: Links,
}

pub(super) struct Index<'a> {
	resources: HashMap<(&'a str, &'a str), &'a Resource>,
	api: Option<&'a TidalApi>,
}

impl<'a> Index<'a> {
	pub(super) fn new(included: &'a [Resource]) -> Self {
		Self {
			resources: included
				.iter()
				.map(|r| ((r.kind.as_str(), r.id.as_str()), r))
				.collect(),
			api: None,
		}
	}

	pub(super) fn with_metadata(api: &'a TidalApi, included: &'a [Resource]) -> Self {
		Self {
			api: Some(api),
			..Self::new(included)
		}
	}

	fn track_sink(&self) -> Option<(&'a TidalApi, TrackMetadataSink)> {
		let api = self.api?;
		Some((api, api.track_metadata?))
	}

	fn get(&self, kind: &str, id: &str) -> Option<&'a Resource> {
		self.resources.get(&(kind, id)).copied()
	}

	pub(super) fn artist(&self, id: &str) -> Option<Artist> {
		self.linked_artist(id, false)
	}

	pub(super) fn linked_artist(&self, id: &str, requested_roles: bool) -> Option<Artist> {
		let r = self.get("artists", id)?;
		self.artist_data(
			r.numeric_id("artists")?,
			Fields::Shared(&r.attributes),
			r.relationships.as_deref(),
			requested_roles,
		)
	}

	pub(super) fn album(&self, id: &str) -> Option<Album> {
		let r = self.get("albums", id)?;
		self.album_data(
			r.numeric_id("albums")?,
			Fields::Shared(&r.attributes),
			r.relationships.as_deref()?,
		)
	}

	pub(super) fn track(&self, id: &str) -> Option<Track> {
		self.track_at(id, 0, 0)
	}

	pub(super) fn streamable(&self, kind: &str, id: &str) -> Option<bool> {
		Some(self.get(kind, id)?.attributes.streamable().unwrap_or(false))
	}

	pub(super) fn track_at(
		&self,
		id: &str,
		track_number: i32,
		volume_number: i32,
	) -> Option<Track> {
		self.track_position(id, None, track_number, volume_number)
	}

	pub(super) fn track_on_album(
		&self,
		id: &str,
		album_id: i64,
		track_number: i32,
		volume_number: i32,
	) -> Option<Track> {
		self.track_position(id, Some(album_id), track_number, volume_number)
	}

	pub(super) fn artwork_url(&self, id: &str) -> Option<&'a str> {
		self.get("artworks", id)?.attributes.artwork.as_deref()
	}

	fn image(&self, art: &Links) -> Option<String> {
		art.data.iter().find_map(|link| {
			let url = self.artwork_url(&link.id)?;
			let path = url.split_once("/images/")?.1.rsplit_once('/')?.0;
			let uuid = path.replace('/', "-");
			uuid::Uuid::try_parse(&uuid).ok().map(|_| uuid)
		})
	}

	fn artists(&self, rel: &Relationships, fields: &Fields<'_>) -> Option<Vec<Artist>> {
		rel.artists
			.data
			.iter()
			.map(|link| {
				if link.kind != "artists" {
					return None;
				}
				self.artist(&link.id).or_else(|| {
					if !matches!(fields, Fields::Shared(_)) || fields.streamable() == Some(true) {
						return None;
					}
					let id = link.id.parse::<i64>().ok().filter(|id| *id > 0)?;
					Some(Artist {
						id,
						name: super::ARTIST_CACHE
							.get(&id)
							.map_or_else(|| "Unknown Artist".into(), |artist| artist.name.clone()),
						..Default::default()
					})
				})
			})
			.collect()
	}

	fn genre(&self, rel: &Relationships) -> Option<String> {
		let link = rel.genres.data.first()?;
		self.get("genres", &link.id)?.attributes.name.clone()
	}

	pub(super) fn decode_artist(&self, mut r: Resource) -> Option<Artist> {
		let artist = self.artist_data(
			r.numeric_id("artists")?,
			Fields::Owned(&mut r.attributes),
			r.relationships.as_deref(),
			true,
		)?;
		if artist.picture.is_none()
			&& r.relationships
				.is_some_and(|rel| !rel.profile_art.data.is_empty())
		{
			return None;
		}
		Some(artist)
	}

	fn artist_data(
		&self,
		id: i64,
		mut a: Fields<'_>,
		rel: Option<&Relationships>,
		requested_roles: bool,
	) -> Option<Artist> {
		let name = field!(a.name).filter(|s| !s.trim().is_empty())?;
		let roles = rel.and_then(|rel| {
			let links = rel.roles.data.as_ref()?;
			let roles = links
				.iter()
				.filter(|link| link.kind == "artistRoles")
				.filter_map(|link| self.get("artistRoles", &link.id)?.attributes.name.clone())
				.filter(|role| !role.trim().is_empty())
				.collect::<Vec<_>>();
			if requested_roles
				&& !rel.roles.continued
				&& roles.len() == links.len()
				&& rel
					.roles
					.meta
					.total
					.is_none_or(|total| usize::try_from(total) == Ok(roles.len()))
				&& let Some(api) = self.api
				&& let Some(sink) = api.artist_roles
			{
				sink(api, id, &roles);
			}
			Some(roles)
		});
		Some(Artist {
			id,
			name,
			picture: rel.and_then(|rel| self.image(&rel.profile_art)),
			url: a.take_url(),
			popularity: a.popularity.map(|p| (100. * p).round() as i32),
			artist_types: roles.filter(|v| !v.is_empty()),
			..Default::default()
		})
	}

	pub(super) fn decode_album(&self, mut r: Resource) -> Option<Album> {
		let rel = r.relationships.as_deref()?;
		let album = self.album_data(
			r.numeric_id("albums")?,
			Fields::Owned(&mut r.attributes),
			rel,
		)?;
		if album.duration.is_none()
			|| album.number_of_tracks.is_none()
			|| (album.cover.is_none() && !rel.cover_art.data.is_empty())
		{
			return None;
		}
		Some(album)
	}

	fn album_data(&self, id: i64, mut a: Fields<'_>, rel: &Relationships) -> Option<Album> {
		let artists = self.artists(rel, &a)?;
		let stream = a.streamable();
		Some(Album {
			id,
			title: field!(a.title).filter(|s| !s.trim().is_empty())?,
			artist: Some(artists.first()?.clone()),
			artists: Some(artists),
			cover: self.image(&rel.cover_art),
			duration: a.duration,
			stream_ready: stream,
			allow_streaming: stream,
			number_of_tracks: a.track_count(),
			number_of_videos: a.number_of_video_items,
			number_of_volumes: a.number_of_volumes,
			release_date: field!(a.release_date),
			explicit: a.explicit,
			audio_quality: a.quality(),
			audio_modes: a.modes(),
			media_metadata: a.metadata(),
			copyright: field!(a.copyright).map(|c| c.text),
			upc: field!(a.barcode_id),
			album_type: field!(a.album_type).or_else(|| field!(a.legacy_type)),
			version: field!(a.version),
			genre: self.genre(rel),
			..Default::default()
		})
	}

	pub(super) fn decode_track(&self, r: Resource) -> Option<Track> {
		self.mix_track(r)
			.filter(|track| track.audio_quality.is_some())
	}

	pub(super) fn mix_track(&self, mut r: Resource) -> Option<Track> {
		self.track_data(
			r.numeric_id("tracks")?,
			Fields::Owned(&mut r.attributes),
			r.relationships.as_deref()?,
			None,
			0,
			0,
		)
	}

	fn track_position(
		&self,
		id: &str,
		album_id: Option<i64>,
		track_number: i32,
		volume_number: i32,
	) -> Option<Track> {
		let r = self.get("tracks", id)?;
		self.track_data(
			r.numeric_id("tracks")?,
			Fields::Shared(&r.attributes),
			r.relationships.as_deref()?,
			album_id,
			track_number,
			volume_number,
		)
	}

	pub(super) fn remember_album_tracks(&self, album: &Album) {
		let Some((api, sink)) = self.track_sink() else {
			return;
		};
		for resource in self.resources.values() {
			if let Some(id) = resource.numeric_id("tracks")
				&& let Some(rel) = resource.relationships.as_deref()
				&& rel
					.albums
					.data
					.iter()
					.any(|link| link.kind == "albums" && link.id.parse::<i64>() == Ok(album.id))
			{
				sink(api, id, &|| {
					self.track_fields(&resource.attributes, rel, album)
				});
			}
		}
	}

	fn track_fields(&self, a: &Attributes, rel: &Relationships, album: &Album) -> Option<Metadata> {
		let mut metadata = Metadata {
			created_at: Some(Arc::from(a.created_at.as_deref()?)),
			release_date: album.release_date.as_deref().map(Arc::from),
			bpm: a.bpm.filter(|bpm| *bpm > 0.0 && bpm.is_finite()),
			isrc: a
				.isrc
				.as_deref()
				.filter(|s| !s.trim().is_empty())
				.map(Arc::from),
			moods: a.tone_tags.clone(),
			..Default::default()
		};
		let artists = album.artists.as_deref()?;
		let mut buf = IntBuf::new();
		metadata.album_artists.reserve(artists.len());
		for artist in artists {
			metadata.album_artists.push((
				Arc::from(buf.format_i64(artist.id)),
				Arc::from(artist.name.as_str()),
			));
		}
		metadata.genres.reserve(rel.genres.data.len());
		for genre in &rel.genres.data {
			let name = self.get("genres", &genre.id)?.attributes.name.as_deref()?;
			if !name.is_empty() {
				metadata.genres.push(Arc::from(name));
			}
		}
		metadata.credits.reserve(rel.credits.data.len());
		for link in &rel.credits.data {
			let credit = self.get("credits", &link.id)?;
			let artist = &credit.relationships.as_ref()?.artist.as_ref()?.data;
			metadata.credits.push(Credit {
				name: Arc::from(credit.attributes.name.as_deref()?),
				role: Arc::from(credit.attributes.role.as_deref()?),
				artist_id: artist.as_ref().map(|item| Arc::clone(&item.id)),
			});
		}
		Some(metadata)
	}

	fn track_data(
		&self,
		id: i64,
		mut a: Fields<'_>,
		rel: &Relationships,
		album_id: Option<i64>,
		track_number: i32,
		volume_number: i32,
	) -> Option<Track> {
		let link = rel.albums.data.iter().find(|link| {
			link.kind == "albums" && album_id.is_none_or(|id| link.id.parse::<i64>() == Ok(id))
		})?;
		let album = self.album(&link.id)?;
		let artists = self.artists(rel, &a)?;
		let track_number = if track_number > 0 {
			track_number
		} else {
			link.meta.track_number
		};
		let volume_number = if volume_number > 0 {
			volume_number
		} else {
			link.meta.volume_number
		};
		if track_number <= 0 || volume_number <= 0 {
			return None;
		}
		let title = field!(a.title).filter(|s| !s.trim().is_empty())?;
		let duration = a.duration?;
		let explicit = a.explicit?;
		let artist = artists.first()?.clone();
		if let Some((api, sink)) = self.track_sink() {
			sink(api, id, &|| self.track_fields(&a, rel, &album));
		}
		let contributors: Vec<_> = rel
			.credits
			.data
			.iter()
			.filter_map(|link| {
				let credit = &self.get("credits", &link.id)?.attributes;
				Some(TrackContributor {
					name: credit.name.clone()?,
					role: credit.role.clone()?,
				})
			})
			.collect();
		Some(Track {
			id,
			title,
			duration,
			track_number,
			volume_number,
			disc_number: Some(volume_number),
			explicit,
			artist,
			artists,
			release_date: album.release_date.clone(),
			album,
			url: a.take_url().unwrap_or_default(),
			audio_quality: a.quality(),
			audio_modes: a.modes(),
			media_metadata: a.metadata(),
			copyright: field!(a.copyright).map(|c| c.text),
			isrc: field!(a.isrc),
			bpm: a.bpm,
			version: field!(a.version),
			genre: self.genre(rel),
			contributors: (!contributors.is_empty()).then_some(contributors),
			..Default::default()
		})
	}

	fn playlist_data(
		&self,
		uuid: String,
		mut a: Fields<'_>,
		rel: Option<&Relationships>,
	) -> Option<Playlist> {
		if uuid.is_empty() {
			return None;
		}
		let image = rel.and_then(|links| self.image(&links.cover_art));
		let custom_image_url = if image.is_none() {
			rel.and_then(|links| self.artwork_url(&links.cover_art.data.first()?.id))
				.map(str::to_owned)
		} else {
			None
		};
		let creator = rel.and_then(|links| {
			Some(Creator {
				id: links.owners.data.first()?.id.parse().ok()?,
				name: links
					.owner_profiles
					.data
					.first()
					.and_then(|link| self.get("artists", &link.id)?.attributes.name.clone()),
			})
		});
		Some(Playlist {
			uuid,
			title: field!(a.name)?,
			playlist_type: field!(a.playlist_type),
			description: field!(a.description),
			url: a.take_url(),
			created: field!(a.created_at),
			last_updated: field!(a.last_modified_at),
			public_playlist: super::playlist_public(a.access_type.as_deref()),
			number_of_tracks: a.track_count().unwrap_or_default(),
			duration: a.duration.unwrap_or_default(),
			creator,
			image,
			custom_image_url,
			..Default::default()
		})
	}

	pub(super) fn playlist(&self, id: &str) -> Option<Playlist> {
		let r = self.get("playlists", id)?;
		self.playlist_data(
			r.id.clone(),
			Fields::Shared(&r.attributes),
			r.relationships.as_deref(),
		)
	}

	pub(super) fn decode_playlist(&self, mut r: Resource) -> Option<Playlist> {
		if r.kind != "playlists" {
			return None;
		}
		self.playlist_data(
			r.id,
			Fields::Owned(&mut r.attributes),
			r.relationships.as_deref(),
		)
	}

	pub(super) fn video(&self, id: &str) -> Option<Video> {
		let r = self.get("videos", id)?;
		let a = &r.attributes;
		let rel = r.relationships.as_ref()?;
		let artists = self.artists(rel, &Fields::Shared(a))?;
		Some(Video {
			id: r.numeric_id("videos")?,
			title: a.title.clone()?,
			duration: a.duration?,
			explicit: a.explicit?,
			artist: artists.first()?.clone(),
			artists,
			album: rel
				.albums
				.data
				.first()
				.and_then(|link| self.album(&link.id)),
			url: a.url().unwrap_or_default(),
		})
	}
}

impl Resource {
	fn numeric_id(&self, kind: &str) -> Option<i64> {
		if self.kind != kind || !self.id.as_bytes().iter().all(u8::is_ascii_digit) {
			return None;
		}
		self.id.parse().ok().filter(|id| *id > 0)
	}
}

impl Url {
	fn sharing(&self) -> bool {
		self.meta
			.as_ref()
			.and_then(|m| m.kind.as_deref())
			.is_none_or(|kind| kind == "TIDAL_SHARING")
	}
}

impl Attributes {
	fn streamable(&self) -> Option<bool> {
		self.availability
			.as_ref()
			.map(|items| items.iter().any(|value| matches!(value, Usage::Stream)))
	}

	fn track_count(&self) -> Option<i32> {
		self.number_of_track_items.or_else(|| {
			let total = self.number_of_items?;
			Some(
				total
					.saturating_sub(self.number_of_video_items.unwrap_or_default())
					.max(0),
			)
		})
	}

	fn url(&self) -> Option<String> {
		self.external_links
			.iter()
			.find(|url| url.sharing())
			.map(|link| link.href.clone())
	}

	fn quality(&self) -> Option<String> {
		let tags = self.media_tags.as_ref()?;
		if tags
			.iter()
			.any(|tag| matches!(tag.as_str(), "HIRES_LOSSLESS" | "HI_RES_LOSSLESS"))
		{
			Some("HI_RES_LOSSLESS".to_owned())
		} else if tags.iter().any(|tag| tag == "LOSSLESS") {
			Some("LOSSLESS".to_owned())
		} else if tags
			.iter()
			.any(|tag| matches!(tag.as_str(), "HIGH" | "DOLBY_ATMOS" | "SONY_360RA"))
		{
			Some("HIGH".to_owned())
		} else if tags.iter().any(|tag| tag == "LOW") {
			Some("LOW".to_owned())
		} else {
			None
		}
	}

	fn modes(&self) -> Option<Vec<String>> {
		let tags = self.media_tags.as_ref()?;
		let mut modes: Vec<_> = tags
			.iter()
			.filter(|tag| matches!(tag.as_str(), "DOLBY_ATMOS" | "SONY_360RA" | "STEREO"))
			.cloned()
			.collect();
		if !modes.iter().any(|m| m == "STEREO")
			&& tags.iter().any(|tag| {
				matches!(
					tag.as_str(),
					"LOSSLESS" | "HIRES_LOSSLESS" | "HI_RES_LOSSLESS"
				)
			}) {
			modes.push("STEREO".to_owned());
		}
		(!modes.is_empty()).then_some(modes)
	}
}

#[cfg(test)]
pub(super) mod tests {
	use super::*;
	use crate::api::tests::browsing_api;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use serde_json::json;
	use std::sync::Arc;
	use std::sync::atomic::{AtomicUsize, Ordering};

	const COVER: &str = "b66a5c40-c34d-4507-a0dc-5f98e46fdd20";

	pub(in crate::api) fn sample(kind: &str, id: i64) -> String {
		let art = json!({"id":"art","type":"artworks","attributes":{"files":[{
			"href":format!("https://resources.tidal.com/images/{}/750x750.jpg", COVER.replace('-',"/")),
			"meta":{"width":750,"height":750}
		}]}});
		let artist = json!({"id":"20","type":"artists","attributes":{
			"name":"Example Band","popularity":0.865,
			"externalLinks":[{"href":"https://tidal.com/browse/artist/20","meta":{"type":"TIDAL_SHARING"}}]
		},"relationships":{
			"profileArt":{"data":[{"id":"art","type":"artworks"}]},
			"roles":{"data":[{"id":"-1","type":"artistRoles"}]}
		}});
		let album = json!({"id":"30","type":"albums","attributes":{
			"title":"Record","releaseDate":"2020-01-02","duration":"PT1H14M39S",
			"explicit":false,"barcodeId":"00017","numberOfTrackItems":13,"numberOfItems":14,
			"numberOfVideoItems":1,"numberOfVolumes":2,"albumType":"EP","type":"ALBUM",
			"version":"Extended","mediaTags":["LOSSLESS"],"availability":["STREAM","DJ"],
			"copyright":{"text":"Record rights"}
		},"relationships":{
			"artists":{"data":[{"id":"20","type":"artists"}]},
			"coverArt":{"data":[{"id":"art","type":"artworks"}]}
		}});
		let track = json!({"id":"40","type":"tracks","attributes":{
			"title":"Sample","version":"feat. Guest","duration":"PT4M35S","explicit":true,
			"mediaTags":["DOLBY_ATMOS"],"bpm":119.0,"isrc":"XXABC0100001","availability":["DJ"],
			"copyright":{"text":"Track rights"}
		},"relationships":{
			"artists":{"data":[{"id":"20","type":"artists"}]},
			"albums":{"data":[{"id":"30","type":"albums","meta":{"volumeNumber":2,"trackNumber":5}}]},
			"genres":{"data":[{"id":"20","type":"genres"}]},
			"credits":{"data":[{"id":"c","type":"credits"}]}
		}});
		let mut included = vec![
			art,
			artist,
			album,
			track,
			json!({"id":"-1","type":"artistRoles","attributes":{"name":"Artist"}}),
			json!({"id":"20","type":"genres","attributes":{"genreName":"Rock"}}),
			json!({"id":"c","type":"credits","attributes":{"name":"Composer","role":"Writer"}}),
		];
		let mut data = included.remove(match kind {
			"artists" => 1,
			"albums" => 2,
			"tracks" => 3,
			_ => panic!("unsupported fixture"),
		});
		data["id"] = json!(id.to_string());
		json!({"data":data,"included":included}).to_string()
	}

	#[test]
	fn artist_role_sink_only_receives_complete_requested_relationships() {
		use crate::session::{Session, SessionOptions};
		static READS: AtomicUsize = AtomicUsize::new(0);
		fn receive(_: &TidalApi, id: i64, roles: &[String]) {
			match id {
				20 | 21 => assert_eq!(roles, ["Artist"]),
				22 => assert!(roles.is_empty()),
				_ => panic!("unexpected role data"),
			}
			READS.fetch_add(1, Ordering::Relaxed);
		}
		let api = TidalApi::new(
			Arc::new(Session::new(SessionOptions::default(), None)),
			false,
		)
		.with_artist_roles(receive);
		let doc: Document<Resource> = serde_json::from_str(&sample("tracks", 40)).expect("track");
		let index = Index::with_metadata(&api, &doc.included);
		assert!(index.artist("20").is_some());
		assert_eq!(READS.load(Ordering::Relaxed), 0);
		assert!(index.linked_artist("20", true).is_some());
		let role = json!({"id":"-1","type":"artistRoles"});
		for (id, roles) in [
			(21, json!({"data":[role]})),
			(22, json!({"data":[]})),
			(23, json!({})),
			(24, json!({"data":[role,{"id":"-2","type":"artistRoles"}]})),
			(
				25,
				json!({"data":[role],"links":{"next":"?page[cursor]=2"}}),
			),
			(26, json!({"data":[role],"meta":{"total":2}})),
		] {
			let data: Resource = serde_json::from_value(json!({
				"id":id.to_string(),"type":"artists","attributes":{"name":"Sample"},
				"relationships":{"roles":roles}
			}))
			.expect("artist");
			assert!(index.decode_artist(data).is_some());
		}
		assert_eq!(READS.load(Ordering::Relaxed), 3);
	}

	#[tokio::test]
	async fn direct_album_opens_share_header_credits_and_check_bulk_counts() {
		use crate::api::relations::fixtures::{tracks, v1_tracks};
		static READS: AtomicUsize = AtomicUsize::new(0);
		fn receive(_: &TidalApi, id: i64, read: &dyn Fn() -> Option<Metadata>) {
			if id == 40
				&& let Some(fields) = read()
			{
				assert_eq!(fields.credits[0].artist_id.as_deref(), Some("55"));
				assert_eq!(fields.album_artists[0].1.as_ref(), "Example Band");
				READS.fetch_add(1, Ordering::Relaxed);
			}
		}
		for (id, count) in [(872309, 2), (872310, 3)] {
			let calls = Arc::new(AtomicUsize::new(0));
			let observed = Arc::clone(&calls);
			let server = MockServer::start(move |req: MockRequest| {
				observed.fetch_add(1, Ordering::Relaxed);
				async move {
					let page = if req.path.contains("/tracks?") {
						v1_tracks(id, 0, 1000, 2, &[40, 41])
					} else if req.path.contains("/relationships/items?") {
						assert_eq!(count, 3);
						tracks(id, &[40, 41, 42])
					} else {
						assert!(req.path.contains("items.credits.artist"));
						assert!(req.path.contains("items.genres"));
						let mut doc: serde_json::Value =
							serde_json::from_str(&sample("albums", id)).expect("album");
						doc["data"]["attributes"]["numberOfTrackItems"] = json!(count);
						for item in doc["included"].as_array_mut().expect("resources") {
							match item["type"].as_str() {
								Some("tracks") => {
									item["relationships"]["albums"]["data"][0]["id"] =
										json!(id.to_string());
									item["attributes"]["createdAt"] = json!("2020-01-01T00:00:00Z");
								}
								Some("credits") => {
									item["relationships"] =
										json!({"artist":{"data":{"type":"artists","id":"55"}}});
								}
								_ => {}
							}
						}
						doc
					};
					MockResponse::json(200, page.to_string())
				}
			})
			.await;
			let mut api = browsing_api(&server, "US");
			Arc::get_mut(&mut api.session).expect("session").user_id = Some(872309);
			api.track_metadata = Some(receive);
			let (album, tracks) = api.album_with_tracks(id).await.expect("album and tracks");
			assert_eq!(album.id, id);
			assert!(tracks.iter().map(|t| t.id).eq(40..40 + count));
			let (_, cached) = api.album_with_tracks(id).await.expect("cached");
			assert!(Arc::ptr_eq(&tracks, &cached));
			assert_eq!(calls.load(Ordering::Relaxed), count as usize);
		}
		assert_eq!(READS.load(Ordering::Relaxed), 2);
	}

	#[tokio::test]
	async fn complete_track_details_supply_catalog_fields_in_one_request() -> Result<(), TidalError>
	{
		static CALLS: AtomicUsize = AtomicUsize::new(0);
		fn receive(_: &TidalApi, id: i64, read: &dyn Fn() -> Option<Metadata>) {
			assert_eq!(id, 872305);
			let fields = read().expect("complete metadata");
			assert_eq!(fields.genres[0].as_ref(), "Rock");
			assert_eq!(fields.created_at.as_deref(), Some("2020-01-01T00:00:00Z"));
			assert_eq!(fields.release_date.as_deref(), Some("2020-01-02"));
			assert_eq!(fields.album_artists[0].0.as_ref(), "20");
			assert_eq!(fields.album_artists[0].1.as_ref(), "Example Band");
			assert_eq!(fields.credits[0].artist_id.as_deref(), Some("55"));
			assert_eq!(fields.credits[0].name.as_ref(), "Composer");
			assert_eq!(fields.moods[0].as_ref(), "Happy");
			assert_eq!(fields.bpm, Some(119.0));
			assert_eq!(fields.isrc.as_deref(), Some("XXABC0100001"));
			CALLS.fetch_add(1, Ordering::Relaxed);
		}
		let server = MockServer::start(|req: MockRequest| async move {
			let url = reqwest::Url::parse(&format!("http://localhost{}", req.path)).expect("URL");
			assert_eq!(url.path(), "/tracks/872305");
			assert!(
				url.query_pairs()
					.any(|(k, v)| k == "includeLinkage" && v == "credits.artist")
			);
			let mut doc: serde_json::Value =
				serde_json::from_str(&sample("tracks", 872305)).expect("track");
			doc["data"]["attributes"]["createdAt"] = json!("2020-01-01T00:00:00Z");
			doc["data"]["attributes"]["toneTags"] = json!(["Happy"]);
			let credit = doc["included"]
				.as_array_mut()
				.and_then(|items| items.last_mut())
				.expect("credit");
			credit["relationships"] = json!({"artist":{"data":{"type":"artists","id":"55"}}});
			MockResponse::json(200, doc.to_string())
		})
		.await;
		let mut api = browsing_api(&server, "US");
		api.track_metadata = Some(receive);
		let track = api.get_track_arc(872305).await?;
		assert_eq!(track.title, "Sample");
		assert_eq!(CALLS.load(Ordering::Relaxed), 1);
		Ok(())
	}

	#[tokio::test]
	async fn discarded_cover_fallback_never_publishes_an_artist_or_roles() -> Result<(), TidalError>
	{
		const ID: i64 = 872411;
		static ROLES: AtomicUsize = AtomicUsize::new(0);
		let server = MockServer::start(|_: MockRequest| async {
			MockResponse::json(200, sample("artists", ID))
		})
		.await;
		let api = browsing_api(&server, "US").with_artist_roles(|_, _, _| {
			ROLES.fetch_add(1, Ordering::Relaxed);
		});
		let waiting = tokio::sync::Notify::new();
		let gate = async {
			waiting.notify_one();
			std::future::pending().await
		};
		tokio::select! {
			_ = waiting.notified() => {}
			_ = api.get_artist_arc_when(ID, gate) => panic!("artist completed before confirmation"),
		}
		assert!(!crate::api::ARTIST_CACHE.contains_key(&ID));
		assert_eq!(ROLES.load(Ordering::Relaxed), 0);
		assert_eq!(api.get_artist_arc(ID).await?.id, ID);
		assert_eq!(ROLES.load(Ordering::Relaxed), 1);
		crate::api::ARTIST_CACHE.invalidate(&ID);
		Ok(())
	}

	#[tokio::test]
	async fn entity_reads_request_matching_relationships_and_preserve_metadata()
	-> Result<(), TidalError> {
		let server = MockServer::start(|req: MockRequest| async move {
			assert_eq!(req.method, "GET");
			assert_eq!(
				req.headers.get("accept").map(String::as_str),
				Some("application/vnd.api+json")
			);
			let url = reqwest::Url::parse(&format!("http://localhost{}", req.path)).expect("URL");
			let (kind, id, include) = match url.path() {
				"/artists/872001" => ("artists", 872001, ARTIST_INCLUDE),
				"/albums/872002" => ("albums", 872002, ALBUM_DETAILS),
				"/tracks/872003" => ("tracks", 872003, TRACK_DETAILS),
				_ => return MockResponse::json(404, "{}"),
			};
			assert!(
				url.query_pairs()
					.any(|(k, v)| k == "include" && v == include)
			);
			assert!(
				url.query_pairs()
					.any(|(k, v)| k == "countryCode" && v == "US")
			);
			MockResponse::json(200, sample(kind, id))
		})
		.await;
		let api = browsing_api(&server, "US");
		let artist = api.get_artist_arc(872001).await?;
		assert_eq!(artist.picture.as_deref(), Some(COVER));
		assert_eq!(artist.popularity, Some(87));
		assert_eq!(
			artist
				.artist_types
				.as_ref()
				.and_then(|t| t.first())
				.map(String::as_str),
			Some("Artist")
		);
		let album = api.get_album_arc(872002).await?;
		assert_eq!(album.cover.as_deref(), Some(COVER));
		assert_eq!(album.duration, Some(4479));
		assert_eq!(album.number_of_tracks, Some(13));
		assert_eq!(album.album_type.as_deref(), Some("EP"));
		assert_eq!(album.version.as_deref(), Some("Extended"));
		assert_eq!(album.allow_streaming, Some(true));
		assert_eq!(album.audio_quality.as_deref(), Some("LOSSLESS"));
		let track = api.get_track_arc(872003).await?;
		assert_eq!(track.album.id, 30);
		assert_eq!(track.artist.id, 20);
		assert_eq!(track.album.cover.as_deref(), Some(COVER));
		assert_eq!(
			(track.track_number, track.volume_number, track.duration),
			(5, 2, 275)
		);
		assert_eq!(track.version.as_deref(), Some("feat. Guest"));
		assert_eq!(track.release_date.as_deref(), Some("2020-01-02"));
		assert_eq!(track.audio_quality.as_deref(), Some("HIGH"));
		assert!(track.explicit);
		assert_eq!(track.genre.as_deref(), Some("Rock"));
		assert_eq!(track.copyright.as_deref(), Some("Track rights"));
		assert_eq!(
			track.contributors.as_ref().expect("credits")[0].role,
			"Writer"
		);
		assert!(track.replay_gain.is_none() && track.peak.is_none());
		Ok(())
	}

	#[tokio::test]
	async fn incomplete_linkage_retries_only_the_legacy_read() -> Result<(), TidalError> {
		let calls = Arc::new(AtomicUsize::new(0));
		let counter = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let attempt = counter.fetch_add(1, Ordering::Relaxed);
			async move {
				assert_eq!(req.method, "GET");
				if attempt == 0 {
					assert!(req.path.contains("include="));
					return MockResponse::json(
						200,
						r#"{"data":{"id":"872004","type":"tracks","attributes":{"title":"Missing album"}}}"#,
					);
				}
				assert!(!req.path.contains("include="));
				MockResponse::json(
					200,
					r#"{"id":872004,"title":"Legacy recording","trackNumber":5}"#,
				)
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		let track = api.get_track_arc(872004).await?;
		assert_eq!(track.title, "Legacy recording");
		assert_eq!(track.track_number, 5);
		assert_eq!(calls.load(Ordering::Relaxed), 2);
		Ok(())
	}

	#[tokio::test]
	async fn failures_do_not_trigger_a_second_api() {
		let observed = Arc::new(AtomicUsize::new(0));
		let calls = Arc::clone(&observed);
		let server = MockServer::start(move |req: MockRequest| {
			calls.fetch_add(1, Ordering::Relaxed);
			async move {
				assert!(req.path.contains("include="));
				if req.path.starts_with("/artists/872005?") {
					MockResponse::json(429, "{}").with_header("Retry-After", "300")
				} else if req.path.starts_with("/artists/872007?") {
					MockResponse::json(503, "{}")
				} else {
					MockResponse::json(403, "{}")
				}
			}
		})
		.await;
		let api = browsing_api(&server, "US");
		api.session
			.options
			.write()
			.expect("options")
			.max_http_retries = Some(0);
		assert!(matches!(
			api.get_artist_arc(872005).await,
			Err(TidalError::RateLimitAfter(300))
		));
		assert!(matches!(
			api.get_artist_arc(872006).await,
			Err(TidalError::ApiError(403, _))
		));
		assert!(matches!(
			api.get_artist_arc(872007).await,
			Err(TidalError::ApiError(503, _))
		));
		assert_eq!(observed.load(Ordering::Relaxed), 3);
	}

	#[test]
	fn nested_records_preserve_positions_and_unavailable_items() -> Result<(), serde_json::Error> {
		let mut doc: Document<Resource> = serde_json::from_str(&sample("tracks", 40))?;
		doc.included.push(doc.data);
		let index = Index::new(&doc.included);
		assert_eq!(index.streamable("tracks", "40"), Some(false));
		assert_eq!(index.streamable("tracks", "99"), None);
		let track = index.track_on_album("40", 30, 4, 1).expect("track");
		assert_eq!((track.track_number, track.volume_number), (4, 1));
		assert!(index.track_on_album("40", 60, 4, 1).is_none());
		assert_eq!(index.track("40").expect("nested track").track_number, 5);
		assert_eq!(
			prefixed("items", "artists,albums.coverArt"),
			"items,items.artists,items.albums.coverArt"
		);
		Ok(())
	}
}
