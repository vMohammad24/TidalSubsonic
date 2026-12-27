use crate::api::subsonic::mapping::{add_contributor, display_artists, format_date};
use crate::api::subsonic::models::{
	Album, Artist, ArtistRef, Contributor, ItemDate, ItemGenre, RecordLabel, Song,
};
use crate::tidal::api::catalog::Metadata;
use std::mem::{size_of, size_of_val};
use std::sync::Arc;

pub(super) struct Fields {
	pub(super) track_ids: Box<[i64]>,
	genres: Box<[ItemGenre]>,
	labels: Arc<[RecordLabel]>,
	moods: Arc<[Arc<str>]>,
	roles: Arc<[String]>,
	album_artists: Arc<[ArtistRef]>,
	display_album_artist: Option<Arc<str>>,
	contributors: Option<Arc<Vec<Contributor>>>,
	display_composer: Option<Arc<String>>,
	created: String,
	release_date: Option<ItemDate>,
	version: Option<Arc<str>>,
	release_type: Option<Arc<str>>,
	bpm: Option<i32>,
	isrc: Option<Arc<str>>,
}

impl From<Metadata> for Fields {
	fn from(data: Metadata) -> Self {
		let mut song = Song {
			album_artists: data
				.album_artists
				.into_iter()
				.filter(|(_, name)| !name.trim().is_empty())
				.map(|(id, name)| ArtistRef {
					id: (!id.is_empty()).then(|| id.to_string()),
					name: name.to_string(),
				})
				.collect(),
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
		let display_album_artist =
			(!song.album_artists.is_empty()).then(|| display_artists(&song.album_artists).into());
		let release_type = data
			.album_type
			.filter(|kind| !kind.trim().is_empty())
			.map(|kind| match kind.as_ref() {
				"ALBUM" => "Album".into(),
				"SINGLE" => "Single".into(),
				"COMPILATION" => "Compilation".into(),
				_ => kind,
			});
		Self {
			track_ids: data.track_ids.into_boxed_slice(),
			genres: data
				.genres
				.into_iter()
				.map(|name| ItemGenre { name })
				.collect(),
			labels: data
				.providers
				.into_iter()
				.map(|name| RecordLabel { name })
				.collect(),
			moods: data.moods.into(),
			roles: data
				.roles
				.iter()
				.map(|role| role.trim())
				.filter(|role| !role.is_empty())
				.map(str::to_ascii_lowercase)
				.collect(),
			album_artists: song.album_artists,
			display_album_artist,
			contributors: song.contributors,
			display_composer,
			created: format_date(data.created_at.as_deref()),
			release_date: data.release_date.as_deref().and_then(ItemDate::parse),
			release_type,
			version: data.version,
			bpm: data
				.bpm
				.map(f64::round)
				.filter(|v| (1.0..=i32::MAX as f64).contains(v))
				.map(|v| v as i32),
			isrc: data.isrc,
		}
	}
}

impl Fields {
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

	pub(super) fn song(&self, song: &mut Song) {
		self.merge_genres(&mut song.genres);
		if !self.created.is_empty() {
			self.created
				.clone_into(song.created.get_or_insert_with(String::new));
		}
		song.year = song
			.year
			.or_else(|| self.release_date.map(|date| date.year));
		song.bpm = song.bpm.or(self.bpm);
		if song.isrc.is_none() {
			song.isrc = self.isrc.as_deref().map(|code| [code.to_owned()]);
		}
		if !self.moods.is_empty() {
			song.moods = Arc::clone(&self.moods);
		}
		if song.album_artists.is_empty() && !self.album_artists.is_empty() {
			song.album_artists = Arc::clone(&self.album_artists);
			song.display_album_artist
				.clone_from(&self.display_album_artist);
		}
		if let Some(credits) = &self.contributors {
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
				}
				_ => {}
			}
		}
		if song.display_composer.is_none() {
			song.display_composer.clone_from(&self.display_composer);
		}
	}

	pub(super) fn album(&self, album: &mut Album) {
		self.merge_genres(&mut album.genres);
		if !self.created.is_empty() {
			self.created.clone_into(&mut album.created);
		}
		album.release_date = album.release_date.or(self.release_date);
		album.year = album
			.year
			.or_else(|| album.release_date.map(|date| date.year));
		if !self.labels.is_empty() {
			album.record_labels = Arc::clone(&self.labels);
		}
		if !self.moods.is_empty() {
			album.moods = Arc::clone(&self.moods);
		}
		if album.version.is_none() {
			album.version = self.version.as_deref().map(str::to_owned);
		}
		if album.release_types.is_empty()
			&& let Some(kind) = self.release_type.as_deref()
		{
			if kind == "Compilation" {
				album.is_compilation = Some(true);
			}
			album.release_types.push(kind.to_owned());
		}
	}

	pub(super) fn artist(&self, artist: &mut Artist) {
		if self.roles.is_empty() {
			return;
		}
		if artist.roles.iter().all(|r| self.roles.contains(r)) {
			artist.roles = Arc::clone(&self.roles);
		} else {
			let mut roles = artist.roles.to_vec();
			roles.extend(
				self.roles
					.iter()
					.filter(|r| !artist.roles.contains(r))
					.cloned(),
			);
			artist.roles = roles.into();
		}
	}

	pub(super) fn weight(&self) -> u32 {
		let artist_bytes =
			|a: &ArtistRef| a.name.capacity() + a.id.as_ref().map_or(0, String::capacity);
		let mut bytes = size_of::<Self>()
			+ size_of_val(self.track_ids.as_ref())
			+ self.created.capacity()
			+ self
				.display_composer
				.as_ref()
				.map_or(0, |name| name.capacity())
			+ [
				&self.display_album_artist,
				&self.isrc,
				&self.version,
				&self.release_type,
			]
			.into_iter()
			.filter_map(Option::as_deref)
			.map(str::len)
			.sum::<usize>()
			+ size_of_val(self.album_artists.as_ref())
			+ self.album_artists.iter().map(artist_bytes).sum::<usize>()
			+ size_of_val(self.roles.as_ref())
			+ self.roles.iter().map(String::capacity).sum::<usize>()
			+ size_of_val(self.genres.as_ref())
			+ self.genres.iter().map(|g| g.name.len()).sum::<usize>()
			+ size_of_val(self.labels.as_ref())
			+ self.labels.iter().map(|l| l.name.len()).sum::<usize>()
			+ size_of_val(self.moods.as_ref())
			+ self.moods.iter().map(|m| m.len()).sum::<usize>();
		if let Some(credits) = &self.contributors {
			bytes += credits.capacity() * size_of::<Contributor>();
			for credit in credits.iter() {
				bytes += credit.role.capacity() + artist_bytes(&credit.artist);
			}
		}
		bytes.min(u32::MAX as usize) as u32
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
		let fields = Fields::from(Metadata {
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
		});
		let mut song = Song::default();
		song.add_genre("Jazz");
		fields.song(&mut song);
		let mut copy = Song::default();
		fields.song(&mut copy);
		assert!(Arc::ptr_eq(&song.album_artists, &copy.album_artists));
		assert!(Arc::ptr_eq(&song.moods, &copy.moods));
		assert!(Arc::ptr_eq(
			song.contributors.as_ref().expect("credits"),
			copy.contributors.as_ref().expect("credits"),
		));
		assert!(fields.weight() > Fields::from(Metadata::default()).weight());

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
	fn supplemental_credits_merge_with_existing_song_and_keep_native_identifiers() {
		let fields = Fields::from(Metadata {
			credits: vec![
				credit("Pen", "Writer", Some("9")),
				credit("Band", "Producer", None),
			],
			bpm: Some(80.0),
			isrc: Some("new".into()),
			..Default::default()
		});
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
		let fields = Fields::from(Metadata {
			providers: vec!["Example Records".into()],
			roles: vec!["Artist".into(), "Producer".into()],
			genres: vec!["Soul".into()],
			moods: vec!["Reflective".into()],
			release_date: Some("1998-03".into()),
			album_type: Some("COMPILATION".into()),
			version: Some("Expanded".into()),
			..Default::default()
		});
		let mut album = Album::default();
		fields.album(&mut album);
		assert_eq!(album.record_labels[0].name.as_ref(), "Example Records");
		assert_eq!(album.moods[0].as_ref(), "Reflective");
		assert_eq!(album.release_types, ["Compilation"]);
		assert_eq!(album.is_compilation, Some(true));
		assert_eq!(album.year, Some(1998));
		assert_eq!(album.release_date.and_then(|d| d.month), Some(3));
		assert_eq!(album.version.as_deref(), Some("Expanded"));
		let mut artist = Artist {
			roles: ["artist".to_owned(), "composer".to_owned()].into(),
			..Default::default()
		};
		fields.artist(&mut artist);
		assert_eq!(artist.roles.as_ref(), ["artist", "composer", "producer"]);
	}
}
