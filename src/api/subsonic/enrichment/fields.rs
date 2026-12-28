use crate::api::subsonic::mapping::{add_contributor, display_artists, format_date};
use crate::api::subsonic::models::{
	Album, Artist, ArtistRef, Contributor, ItemDate, ItemGenre, RecordLabel, Song,
};
use crate::db::library::ItemKind;
use crate::tidal::api::catalog::Metadata;
use std::mem::{size_of, size_of_val};
use std::sync::Arc;

#[derive(Clone)]
pub(super) enum Fields {
	Song(Arc<SongFields>),
	Album(Arc<AlbumFields>),
	Artist(Arc<[String]>),
	Empty,
}

pub(super) struct SongFields {
	common: Common,
	album_artists: Option<Arc<[ArtistRef]>>,
	display_album_artist: Option<Arc<str>>,
	contributors: Option<Arc<Vec<Contributor>>>,
	display_composer: Option<Arc<String>>,
	year: Option<i32>,
	bpm: Option<i32>,
	isrc: Option<Arc<str>>,
}

pub(super) struct AlbumFields {
	common: Common,
	labels: Option<Arc<[RecordLabel]>>,
	release_date: Option<ItemDate>,
	version: Option<Arc<str>>,
	release_type: Option<Arc<str>>,
}

struct Common {
	genres: Box<[ItemGenre]>,
	moods: Option<Arc<[Arc<str>]>>,
	created: Box<str>,
}

fn arc_bytes<T: ?Sized>(value: &Arc<T>) -> usize {
	2 * size_of::<usize>() + size_of_val(value.as_ref()).next_multiple_of(size_of::<usize>())
}

fn artist_bytes(artist: &ArtistRef) -> usize {
	artist.name.capacity() + artist.id.as_ref().map_or(0, String::capacity)
}

impl Common {
	fn take(data: &mut Metadata) -> Self {
		Self {
			genres: std::mem::take(&mut data.genres)
				.into_iter()
				.map(|name| ItemGenre { name })
				.collect(),
			moods: (!data.moods.is_empty()).then(|| std::mem::take(&mut data.moods).into()),
			created: format_date(data.created_at.as_deref()).into_boxed_str(),
		}
	}

	fn heap_bytes(&self) -> usize {
		self.created.len()
			+ size_of_val(self.genres.as_ref())
			+ self
				.genres
				.iter()
				.map(|g| arc_bytes(&g.name))
				.sum::<usize>()
			+ self.moods.as_ref().map_or(0, |moods| {
				arc_bytes(moods) + moods.iter().map(arc_bytes).sum::<usize>()
			})
	}

	fn merge_genres(&self, genres: &mut Vec<ItemGenre>) {
		if genres.is_empty() {
			genres.extend_from_slice(&self.genres);
			return;
		}
		for genre in &self.genres {
			if !genres
				.iter()
				.any(|g| g.name.eq_ignore_ascii_case(&genre.name))
			{
				genres.push(genre.clone());
			}
		}
	}
}

impl SongFields {
	fn new(mut data: Metadata) -> Self {
		let common = Common::take(&mut data);
		let album_artists: Vec<_> = data
			.album_artists
			.into_iter()
			.filter(|(_, name)| !name.trim().is_empty())
			.map(|(id, name)| ArtistRef {
				id: (!id.is_empty()).then(|| id.to_string()),
				name: name.to_string(),
			})
			.collect();
		let display_album_artist =
			(!album_artists.is_empty()).then(|| display_artists(&album_artists).into());
		let album_artists = (!album_artists.is_empty()).then(|| Arc::from(album_artists));
		let (contributors, display_composer) = if data.credits.is_empty() {
			(None, None)
		} else {
			let mut song = Song {
				album_artists: album_artists.clone().unwrap_or_default(),
				..Default::default()
			};
			for credit in data.credits {
				add_contributor(
					&mut song,
					&credit.name,
					&credit.role,
					credit.artist_id.as_deref(),
				);
			}
			if let Some(credits) = song.contributors.as_mut().and_then(Arc::get_mut) {
				credits.shrink_to_fit();
			}
			let display_composer = song.display_composer.or_else(|| {
				let mut names = String::new();
				for credit in song.contributors.as_deref()? {
					if matches!(credit.role.as_str(), "writer" | "songwriter") {
						if !names.is_empty() {
							names.push_str(", ");
						}
						names.push_str(&credit.artist.name);
					}
				}
				(!names.is_empty()).then(|| Arc::new(names))
			});

			(song.contributors, display_composer)
		};
		Self {
			common,
			album_artists,
			display_album_artist,
			contributors,
			display_composer,
			year: data
				.release_date
				.as_deref()
				.and_then(ItemDate::parse)
				.map(|date| date.year),
			bpm: data
				.bpm
				.map(f64::round)
				.filter(|v| (1.0..=i32::MAX as f64).contains(v))
				.map(|v| v as i32),
			isrc: data.isrc,
		}
	}

	fn heap_bytes(&self) -> usize {
		self.common.heap_bytes()
			+ self.album_artists.as_ref().map_or(0, |artists| {
				arc_bytes(artists) + artists.iter().map(artist_bytes).sum::<usize>()
			}) + self.display_album_artist.as_ref().map_or(0, arc_bytes)
			+ self.isrc.as_ref().map_or(0, arc_bytes)
			+ self
				.display_composer
				.as_ref()
				.map_or(0, |name| arc_bytes(name) + name.capacity())
			+ self.contributors.as_ref().map_or(0, |credits| {
				arc_bytes(credits)
					+ credits.capacity() * size_of::<Contributor>()
					+ credits
						.iter()
						.map(|credit| {
							credit.role.capacity()
								+ credit.sub_role.as_ref().map_or(0, String::capacity)
								+ artist_bytes(&credit.artist)
						})
						.sum::<usize>()
			})
	}
}

impl AlbumFields {
	fn new(mut data: Metadata) -> Self {
		Self {
			common: Common::take(&mut data),
			labels: (!data.providers.is_empty()).then(|| {
				data.providers
					.into_iter()
					.map(|name| RecordLabel { name })
					.collect()
			}),
			release_date: data.release_date.as_deref().and_then(ItemDate::parse),
			version: data.version,
			release_type: data.album_type.filter(|kind| !kind.trim().is_empty()),
		}
	}

	fn heap_bytes(&self) -> usize {
		self.common.heap_bytes()
			+ self.labels.as_ref().map_or(0, |labels| {
				arc_bytes(labels) + labels.iter().map(|l| arc_bytes(&l.name)).sum::<usize>()
			}) + self.version.as_ref().map_or(0, arc_bytes)
			+ self.release_type.as_ref().map_or(0, arc_bytes)
	}
}

impl Fields {
	pub(super) fn new(kind: ItemKind, data: Metadata) -> Self {
		match kind {
			ItemKind::Song => Self::Song(Arc::new(SongFields::new(data))),
			ItemKind::Album => Self::Album(Arc::new(AlbumFields::new(data))),
			ItemKind::Artist => Self::from_roles(data.roles.iter().map(AsRef::as_ref)),
		}
	}

	pub(super) fn from_roles<'a>(roles: impl Iterator<Item = &'a str>) -> Self {
		let roles: Vec<_> = roles
			.map(str::trim)
			.filter(|role| !role.is_empty())
			.map(str::to_ascii_lowercase)
			.collect();
		if roles.is_empty() {
			Self::Empty
		} else {
			Self::Artist(roles.into())
		}
	}

	pub(super) fn weight(&self) -> u32 {
		let heap = match self {
			Self::Song(fields) => arc_bytes(fields) + fields.heap_bytes(),
			Self::Album(fields) => arc_bytes(fields) + fields.heap_bytes(),
			Self::Artist(roles) => {
				arc_bytes(roles) + roles.iter().map(String::capacity).sum::<usize>()
			}
			Self::Empty => 0,
		};
		(size_of::<Self>() + heap).min(u32::MAX as usize) as u32
	}

	pub(super) fn song(&self, song: &mut Song) {
		let Self::Song(fields) = self else { return };
		fields.common.merge_genres(&mut song.genres);
		if !fields.common.created.is_empty() {
			fields
				.common
				.created
				.as_ref()
				.clone_into(song.created.get_or_insert_with(String::new));
		}
		song.year = song.year.or(fields.year);
		song.bpm = song.bpm.or(fields.bpm);
		if song.isrc.is_none() {
			song.isrc = fields.isrc.as_deref().map(|code| [code.to_owned()]);
		}
		if let Some(moods) = &fields.common.moods {
			song.moods = Arc::clone(moods);
		}
		if song.album_artists.is_empty()
			&& let Some(artists) = &fields.album_artists
		{
			song.album_artists = Arc::clone(artists);
			song.display_album_artist
				.clone_from(&fields.display_album_artist);
		}
		if let Some(credits) = &fields.contributors {
			match &song.contributors {
				None => song.contributors = Some(Arc::clone(credits)),
				Some(existing) if !Arc::ptr_eq(existing, credits) => {
					for credit in credits.iter() {
						add_contributor(
							song,
							&credit.artist.name,
							&credit.role,
							credit.artist.id.as_deref(),
						);
					}
					if song.contributors.as_ref() == Some(credits) {
						song.contributors = Some(Arc::clone(credits));
					}
				}
				_ => {}
			}
		}
		if song.display_composer.is_none() {
			song.display_composer.clone_from(&fields.display_composer);
		}
	}

	pub(super) fn album(&self, album: &mut Album) {
		let Self::Album(fields) = self else { return };
		fields.common.merge_genres(&mut album.genres);
		if !fields.common.created.is_empty() {
			fields
				.common
				.created
				.as_ref()
				.clone_into(&mut album.created);
		}
		album.release_date = album.release_date.or(fields.release_date);
		album.year = album
			.year
			.or_else(|| album.release_date.map(|date| date.year));
		if let Some(labels) = &fields.labels {
			album.record_labels = Arc::clone(labels);
		}
		if let Some(moods) = &fields.common.moods {
			album.moods = Arc::clone(moods);
		}
		if album.version.is_none() {
			album.version = fields.version.as_deref().map(str::to_owned);
		}
		if album.release_types.is_empty()
			&& let Some(kind) = fields.release_type.as_deref()
		{
			let kind = match kind {
				"ALBUM" => "Album",
				"SINGLE" => "Single",
				"COMPILATION" => "Compilation",
				_ => kind,
			};
			if kind == "Compilation" {
				album.is_compilation = Some(true);
			}
			album.release_types.push(kind.to_owned());
		}
	}

	pub(super) fn artist(&self, artist: &mut Artist) {
		let Self::Artist(cached) = self else { return };
		if artist.roles.iter().all(|r| cached.contains(r)) {
			artist.roles = Arc::clone(cached);
		} else if !cached.iter().all(|role| artist.roles.contains(role)) {
			let mut roles = artist.roles.to_vec();
			roles.extend(cached.iter().filter(|r| !artist.roles.contains(r)).cloned());
			artist.roles = roles.into();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::api::subsonic::models::SubsonicResponseWrapper;
	use crate::api::subsonic::response::serialize_subsonic_json_into;
	use crate::tidal::api::catalog::Credit;

	fn credit(name: &str, role: &str, id: Option<&str>) -> Credit {
		Credit {
			name: name.into(),
			role: role.into(),
			artist_id: id.map(Arc::from),
		}
	}

	#[test]
	fn song_projection_shares_cached_credits_and_preserves_requested_genres()
	-> Result<(), Box<dyn std::error::Error>> {
		let fields = Fields::new(
			ItemKind::Song,
			Metadata {
				genres: vec!["jazz".into(), "Fusion".into()],
				moods: vec!["Bright".into()],
				album_artists: vec![("7".into(), "Band".into())],
				credits: vec![
					credit("Writer", "Writer", None),
					credit("Band", "Composer", None),
					credit("Band", "Composer", Some("7")),
				],
				release_date: Some("2017-04-10".into()),
				created_at: Some("2017-03-01T12:00:00Z".into()),
				bpm: Some(115.6),
				isrc: Some("ZZ1230000001".into()),
				..Default::default()
			},
		);
		let mut song = Song::default();
		song.add_genre("Jazz");
		fields.song(&mut song);
		let mut copy = Song::default();
		fields.clone().song(&mut copy);
		assert!(Arc::ptr_eq(&song.album_artists, &copy.album_artists));
		assert!(Arc::ptr_eq(&song.moods, &copy.moods));
		assert!(Arc::ptr_eq(
			song.contributors.as_ref().expect("credits"),
			copy.contributors.as_ref().expect("credits"),
		));
		assert!(fields.weight() > Fields::new(ItemKind::Song, Metadata::default()).weight());

		let mut wrapper = SubsonicResponseWrapper::ok();
		wrapper.response.song = Some(song);
		let mut bytes = Vec::new();
		serialize_subsonic_json_into(&wrapper, &mut bytes)?;
		let json: serde_json::Value = serde_json::from_slice(&bytes)?;
		let song = &json["subsonic-response"]["song"];
		assert_eq!(song["genre"], "Jazz");
		assert_eq!(song["genres"][1]["name"], "Fusion");
		assert_eq!(song["bpm"], 116);
		assert_eq!(song["year"], 2017);
		assert_eq!(song["isrc"][0], "ZZ1230000001");
		assert_eq!(song["created"], "2017-03-01T12:00:00+00:00");
		assert_eq!(song["displayComposer"], "Band");
		assert_eq!(song["displayAlbumArtist"], "Band");
		assert_eq!(song["albumArtists"][0]["id"], "7");
		assert_eq!(song["contributors"].as_array().map(Vec::len), Some(2));
		assert_eq!(song["contributors"][1]["artist"]["id"], "7");
		let xml = quick_xml::se::to_string(&wrapper.response)?;
		assert!(xml.contains(r#"displayComposer="Band""#));
		assert!(xml.contains(r#"<genres name="Fusion"/>"#));
		Ok(())
	}

	#[test]
	fn matching_credits_share_storage_after_merging_identifiers() {
		let fields = Fields::new(
			ItemKind::Song,
			Metadata {
				credits: vec![credit("Pen", "Writer", Some("9"))],
				..Default::default()
			},
		);
		let mut reference = Song::default();
		fields.song(&mut reference);
		let expected = reference.contributors.as_ref().expect("reference");
		for id in [None, Some("9"), Some("8")] {
			let mut song = Song::default();
			add_contributor(&mut song, "Pen", "Writer", id);
			fields.song(&mut song);
			let credits = song.contributors.as_ref().expect("credits");
			assert_eq!(credits[0].artist.id.as_deref(), id.or(Some("9")));
			assert_eq!(Arc::ptr_eq(expected, credits), id != Some("8"));
		}
	}

	#[test]
	fn supplemental_credits_merge_with_existing_song_and_keep_native_identifiers() {
		let fields = Fields::new(
			ItemKind::Song,
			Metadata {
				credits: vec![
					credit("Pen", "Writer", Some("9")),
					credit("Band", "Producer", None),
				],
				bpm: Some(80.0),
				isrc: Some("new".into()),
				..Default::default()
			},
		);
		let mut song = Song {
			isrc: Some(["original".into()]),
			bpm: Some(88),
			..Default::default()
		};
		add_contributor(&mut song, "Pen", "writer", None);
		fields.song(&mut song);
		assert_eq!(song.bpm, Some(88));
		assert_eq!(
			song.isrc.as_ref().map(|ids| ids[0].as_str()),
			Some("original")
		);
		assert_eq!(
			song.display_composer.as_deref().map(String::as_str),
			Some("Pen")
		);
		let credits = song.contributors.as_deref().expect("credits");
		assert_eq!(credits.len(), 2);
		assert_eq!(credits[0].artist.id.as_deref(), Some("9"));
		assert_eq!(credits[1].role, "producer");
	}

	#[test]
	fn album_and_artist_use_labels_moods_and_roles_without_discarding_local_values() {
		let fields = Fields::new(
			ItemKind::Album,
			Metadata {
				providers: vec!["Example Records".into()],
				genres: vec!["Soul".into()],
				moods: vec!["Reflective".into()],
				release_date: Some("1998-03".into()),
				album_type: Some("COMPILATION".into()),
				version: Some("Expanded".into()),
				..Default::default()
			},
		);
		let mut album = Album::default();
		fields.album(&mut album);
		assert_eq!(album.record_labels[0].name.as_ref(), "Example Records");
		assert_eq!(album.moods[0].as_ref(), "Reflective");
		assert_eq!(album.release_types, ["Compilation"]);
		assert_eq!(album.is_compilation, Some(true));
		assert_eq!(album.year, Some(1998));
		assert_eq!(album.release_date.and_then(|d| d.month), Some(3));
		assert_eq!(album.version.as_deref(), Some("Expanded"));
		let fields = Fields::new(
			ItemKind::Artist,
			Metadata {
				roles: vec!["Artist".into(), "Producer".into()],
				..Default::default()
			},
		);
		let mut artist = Artist {
			roles: ["artist".to_owned(), "composer".to_owned()].into(),
			..Default::default()
		};
		fields.artist(&mut artist);
		assert_eq!(artist.roles.as_ref(), ["artist", "composer", "producer"]);
	}

	#[test]
	fn catalog_fields_do_not_duplicate_cached_track_lists() {
		let data = || Metadata {
			track_ids: vec![4, 8, 4, 1],
			..Default::default()
		};
		for kind in [ItemKind::Album, ItemKind::Song, ItemKind::Artist] {
			let fields = Fields::new(kind, data());
			assert_eq!(
				fields.weight(),
				Fields::new(kind, Metadata::default()).weight()
			);
		}
	}

	#[test]
	fn artists_share_roles_and_discard_unrelated_metadata() {
		let fields = Fields::new(
			ItemKind::Artist,
			Metadata {
				roles: vec!["  Producer ".into()],
				credits: vec![credit("Band", "Composer", None)],
				providers: vec!["Label".into()],
				moods: vec!["Reflective".into()],
				..Default::default()
			},
		);
		let mut first = Artist::default();
		let mut second = Artist::default();
		fields.artist(&mut first);
		fields.clone().artist(&mut second);
		assert!(Arc::ptr_eq(&first.roles, &second.roles));
		assert_eq!(first.roles.as_ref(), ["producer"]);
		assert_eq!(
			fields.weight() as usize,
			size_of::<Fields>() + arc_bytes(&first.roles) + first.roles[0].capacity()
		);
		let empty = Fields::new(ItemKind::Artist, Metadata::default());
		assert_eq!(empty.weight() as usize, size_of::<Fields>());
		empty.artist(&mut first);
		assert!(Arc::ptr_eq(&first.roles, &second.roles));
	}
}
