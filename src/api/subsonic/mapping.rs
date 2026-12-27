use std::sync::Arc;
mod playback;
pub(crate) use playback::{PlaybackProbe, apply_cached_playback};

use crate::api::subsonic::middleware::{StarredGuard, SubsonicContext};
use crate::api::subsonic::models::{
	Album, Artist, ArtistRef, Contributor, ItemDate, ItemGenre, Playlist, ReplayGain, Song,
};
use crate::api::subsonic::visibility::VisibilityPolicy;
use crate::db::LocalPlaylistWithCount;
use crate::tidal::api::{ALBUM_CACHE, ARTIST_ALBUM_COUNT_CACHE, ARTIST_CACHE, TRACK_CACHE};
use crate::tidal::models::entities::{
	Album as TidalAlbum, Artist as TidalArtist, Playlist as TidalPlaylist, Track as TidalTrack,
};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use std::borrow::{Borrow, Cow};
use std::collections::HashMap;

#[inline]
fn format_i64_buf(value: i64, buf: &mut [u8; 20]) -> &str {
	let negative = value < 0;
	let mut mag = value.unsigned_abs();
	let mut pos = buf.len();
	loop {
		pos -= 1;
		buf[pos] = b'0' + (mag % 10) as u8;
		mag /= 10;
		if mag == 0 {
			break;
		}
	}
	if negative {
		pos -= 1;
		buf[pos] = b'-';
	}
	std::str::from_utf8(&buf[pos..]).unwrap_or_default()
}

#[inline]
fn parse_ascii_digits_u32(bytes: &[u8]) -> Option<u32> {
	let mut acc = 0u32;
	for &b in bytes {
		if !b.is_ascii_digit() {
			return None;
		}
		acc = acc * 10 + (b - b'0') as u32;
	}
	Some(acc)
}

pub(crate) fn build_tidal_image_url(cover_art: &str, size_suffix: &str) -> String {
	const PREFIX: &str = "https://resources.tidal.com/images/";
	let mut url = String::with_capacity(PREFIX.len() + cover_art.len() + size_suffix.len());
	url.push_str(PREFIX);
	let mut rest = cover_art;
	while let Some((before, after)) = rest.split_once('-') {
		url.push_str(before);
		url.push('/');
		rest = after;
	}
	url.push_str(rest);
	url.push_str(size_suffix);
	url
}

pub(crate) fn format_date(date_str: Option<&str>) -> String {
	let date_str = match date_str {
		Some(d) => {
			let trimmed = d.trim();
			if trimmed.is_empty() {
				return String::new();
			}
			trimmed
		}
		None => return String::new(),
	};

	if date_str.contains('T') {
		if let Ok(dt) = DateTime::parse_from_rfc3339(date_str) {
			return dt.with_timezone(&Utc).to_rfc3339();
		}
		if let Ok(dt) = DateTime::parse_from_str(date_str, "%Y-%m-%dT%H:%M:%S%.3f%z") {
			return dt.with_timezone(&Utc).to_rfc3339();
		}
	} else {
		let bytes = date_str.as_bytes();
		match bytes.len() {
			10 => {
				if bytes[4] == b'-'
					&& bytes[7] == b'-'
					&& let (Some(year), Some(month), Some(day)) = (
						parse_ascii_digits_u32(&bytes[0..4]),
						parse_ascii_digits_u32(&bytes[5..7]),
						parse_ascii_digits_u32(&bytes[8..10]),
					) && NaiveDate::from_ymd_opt(year as i32, month, day).is_some()
				{
					let mut out = String::with_capacity(25);
					out.push_str(date_str);
					out.push_str("T00:00:00+00:00");
					return out;
				}
				if let Ok(nd) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
					&& let Some(dt) = nd.and_hms_opt(0, 0, 0)
				{
					return dt.and_utc().to_rfc3339();
				}
			}
			7 => {
				if bytes[4] == b'-'
					&& let (Some(year), Some(month)) = (
						parse_ascii_digits_u32(&bytes[0..4]),
						parse_ascii_digits_u32(&bytes[5..7]),
					) && NaiveDate::from_ymd_opt(year as i32, month, 1).is_some()
				{
					let mut out = String::with_capacity(25);
					out.push_str(date_str);
					out.push_str("-01T00:00:00+00:00");
					return out;
				}
			}
			4 => {
				if let Some(year) = parse_ascii_digits_u32(bytes)
					&& NaiveDate::from_ymd_opt(year as i32, 1, 1).is_some()
				{
					let mut out = String::with_capacity(25);
					out.push_str(date_str);
					out.push_str("-01-01T00:00:00+00:00");
					return out;
				}
			}
			_ => {}
		}
	}

	String::new()
}

pub(crate) fn extract_year(date_str: Option<&str>) -> Option<i32> {
	let date_str = date_str?.trim();
	let bytes = date_str.as_bytes();
	if bytes.len() >= 4
		&& let Some(year) = parse_ascii_digits_u32(&bytes[0..4])
	{
		return Some(year as i32);
	}

	if let Ok(dt) = DateTime::parse_from_rfc3339(date_str) {
		return Some(dt.year());
	}
	if let Ok(nd) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
		return Some(nd.year());
	}
	if let Some(prefix) = date_str.get(0..4) {
		return prefix.parse::<i32>().ok();
	}

	None
}

impl ItemDate {
	pub(crate) fn parse(date: &str) -> Option<Self> {
		let date = date.trim().split('T').next()?;
		let mut parts = date.split('-');
		let raw_year = parts.next()?;
		let year = raw_year.parse::<i32>().ok()?;
		if raw_year.len() != 4 || year <= 0 {
			return None;
		}
		let month = parts.next().map(str::parse::<u32>).transpose().ok()?;
		let day = parts.next().map(str::parse::<u32>).transpose().ok()?;
		if parts.next().is_some() {
			return None;
		}
		NaiveDate::from_ymd_opt(year, month.unwrap_or(1), day.unwrap_or(1))?;
		Some(Self { year, month, day })
	}
}

fn add_genre(genres: &mut Vec<ItemGenre>, name: &str) {
	let name = name.trim();
	if !name.is_empty() && !genres.iter().any(|g| g.name.eq_ignore_ascii_case(name)) {
		genres.push(ItemGenre {
			name: Arc::from(name),
		});
	}
}

impl Song {
	pub(crate) fn add_genre(&mut self, name: &str) {
		add_genre(&mut self.genres, name);
	}
}

impl Album {
	pub(crate) fn add_genre(&mut self, name: &str) {
		add_genre(&mut self.genres, name);
	}
}

fn artist_ref(id: i64, name: String) -> ArtistRef {
	ArtistRef {
		id: (id > 0).then(|| id.to_string()),
		name,
	}
}

impl From<TidalArtist> for ArtistRef {
	fn from(artist: TidalArtist) -> Self {
		artist_ref(artist.id, artist.name)
	}
}

impl From<&TidalArtist> for ArtistRef {
	fn from(artist: &TidalArtist) -> Self {
		artist_ref(artist.id, artist.name.clone())
	}
}

fn credits<T: Into<ArtistRef>>(
	artists: impl IntoIterator<Item = T>,
	primary: Option<T>,
	fallback: Option<&[TidalArtist]>,
) -> Vec<ArtistRef> {
	let artists = artists.into_iter();
	let mut refs = Vec::with_capacity(artists.size_hint().0.max(usize::from(primary.is_some())));
	for artist in artists {
		let artist: ArtistRef = artist.into();
		if !artist.name.trim().is_empty() {
			refs.push(artist);
		}
	}
	if refs.is_empty()
		&& let Some(artist) = primary.map(Into::into)
		&& !artist.name.trim().is_empty()
	{
		refs.push(artist);
	}
	if refs.is_empty()
		&& let Some(fallback) = fallback
	{
		refs.extend(
			fallback
				.iter()
				.filter(|a| !a.name.trim().is_empty())
				.map(ArtistRef::from),
		);
	}
	refs
}

pub(super) fn display_artists(artists: &[ArtistRef]) -> String {
	let mut names = artists.iter().map(|a| a.name.as_str());
	let Some(first) = names.next() else {
		return String::new();
	};
	let mut display =
		String::with_capacity(first.len() + names.clone().map(|n| n.len() + 2).sum::<usize>());
	display.push_str(first);
	for name in names {
		display.push_str(", ");
		display.push_str(name);
	}
	display
}

pub(crate) fn add_contributor(song: &mut Song, name: &str, role: &str, id: Option<&str>) {
	let name = name.trim();
	let role = role.trim();
	if name.is_empty() || role.is_empty() {
		return;
	}
	let id = id.filter(|value| !value.is_empty()).or_else(|| {
		song.artists
			.iter()
			.chain(song.album_artists.iter())
			.find(|artist| artist.name.eq_ignore_ascii_case(name))
			.and_then(|artist| artist.id.as_deref())
	});
	let credits = Arc::make_mut(song.contributors.get_or_insert_with(Arc::default));
	if let Some(existing) = credits
		.iter_mut()
		.find(|c| c.artist.name.eq_ignore_ascii_case(name) && c.role.eq_ignore_ascii_case(role))
	{
		if existing.artist.id.is_none() {
			existing.artist.id = id.map(str::to_owned);
		}
		return;
	}
	if role.eq_ignore_ascii_case("composer") {
		let display = Arc::make_mut(song.display_composer.get_or_insert_with(Arc::default));
		if !display.is_empty() {
			display.push_str(", ");
		}
		display.push_str(name);
	}
	credits.push(Contributor {
		role: role.to_ascii_lowercase(),
		sub_role: None,
		artist: ArtistRef {
			id: id.map(str::to_owned),
			name: name.to_owned(),
		},
	});
}

fn audio_format(track: &TidalTrack) -> (&'static str, &'static str, i32) {
	let quality = track.audio_quality.as_deref();
	let bit_rate = match quality {
		Some("LOW") => 96,
		Some("HIGH") => 320,
		Some("LOSSLESS") => 1411,
		Some("HI_RES" | "HI_RES_LOSSLESS") => 9216,
		_ => 0,
	};
	let modes = track.audio_modes.as_deref().unwrap_or_default();
	let atmos = modes.iter().any(|mode| mode == "DOLBY_ATMOS")
		|| track
			.media_metadata
			.as_ref()
			.and_then(|meta| meta.tags.as_deref())
			.is_some_and(|tags| tags.iter().any(|tag| tag == "DOLBY_ATMOS"));
	if matches!(quality, Some("LOW" | "HIGH"))
		|| (atmos && !modes.iter().any(|mode| mode == "STEREO"))
	{
		("audio/mp4", "m4a", bit_rate)
	} else if bit_rate > 0 {
		("audio/flac", "flac", bit_rate)
	} else {
		("", "", 0)
	}
}

fn artist_roles(types: Option<&[String]>) -> Arc<[String]> {
	types
		.unwrap_or_default()
		.iter()
		.map(|role| role.trim())
		.filter(|role| !role.is_empty())
		.map(str::to_ascii_lowercase)
		.collect()
}

#[inline]
fn explicit_status_cow(explicit: bool) -> Option<Cow<'static, str>> {
	Some(Cow::Borrowed(if explicit { "explicit" } else { "clean" }))
}

#[cfg(test)]
fn cache_artist_if_missing(artist: &TidalArtist) {
	if !ARTIST_CACHE.contains_key(&artist.id) {
		artist.cache();
	}
}

#[cfg(test)]
fn cache_album_if_missing(album: &TidalAlbum) {
	if !ALBUM_CACHE.contains_key(&album.id) {
		album.cache();
	}
}

#[cfg(test)]
fn cache_track_if_missing(track: &TidalTrack) {
	if !TRACK_CACHE.contains_key(&track.id) {
		track.cache();
	}
}

#[cfg(test)]
pub fn map_tidal_artist_to_subsonic(
	artist: &TidalArtist,
	subsonic_ctx: Option<&SubsonicContext>,
) -> Artist {
	cache_artist_if_missing(artist);
	let starred_lookup = subsonic_ctx.map(SubsonicContext::starred_lookup);
	let starred_guard = match &starred_lookup {
		Some(lookup) => lookup.read(),
		None => StarredGuard::empty(),
	};
	map_tidal_artist_ref_with_starred(artist, &starred_guard)
}

pub(crate) fn map_tidal_artist_ref_with_starred(
	artist: &TidalArtist,
	starred: &StarredGuard<'_>,
) -> Artist {
	let cover_art = artist
		.picture
		.as_deref()
		.or(artist.selected_album_cover_fallback.as_deref())
		.unwrap_or("");

	let artist_image_url =
		(!cover_art.is_empty()).then(|| build_tidal_image_url(cover_art, "/750x750.jpg"));

	let mut id_buf = [0u8; 20];
	Artist {
		id: format_i64_buf(artist.id, &mut id_buf).to_string(),
		name: artist.name.clone(),
		cover_art: cover_art.to_string(),
		album_count: ARTIST_ALBUM_COUNT_CACHE.get(&artist.id).unwrap_or(1),
		album: None,
		starred: starred.get(artist.id).map(|d| format_date(Some(d))),
		artist_image_url,
		stats: Default::default(),
		roles: artist_roles(artist.artist_types.as_deref()),
	}
}

pub(crate) fn map_tidal_artist_into_subsonic_with_starred(
	artist: TidalArtist,
	starred: &StarredGuard<'_>,
) -> Artist {
	let cover_art = artist
		.picture
		.or(artist.selected_album_cover_fallback)
		.unwrap_or_default();

	let artist_image_url =
		(!cover_art.is_empty()).then(|| build_tidal_image_url(&cover_art, "/750x750.jpg"));

	let mut id_buf = [0u8; 20];
	Artist {
		id: format_i64_buf(artist.id, &mut id_buf).to_string(),
		name: artist.name,
		cover_art,
		album_count: ARTIST_ALBUM_COUNT_CACHE.get(&artist.id).unwrap_or(1),
		album: None,
		starred: starred.get(artist.id).map(|d| format_date(Some(d))),
		artist_image_url,
		stats: Default::default(),
		roles: artist_roles(artist.artist_types.as_deref()),
	}
}

pub(crate) fn map_tidal_artists_batch(
	artists: impl IntoIterator<Item = TidalArtist>,
	subsonic_ctx: &SubsonicContext,
	cache_missing: bool,
) -> Vec<Artist> {
	let iter = artists.into_iter();
	let mut result = Vec::with_capacity(iter.size_hint().0);
	let starred_lookup = subsonic_ctx.starred_lookup();
	let starred = starred_lookup.read();
	for artist in iter {
		if cache_missing && !ARTIST_CACHE.contains_key(&artist.id) {
			let cached = artist.into_cached_arc();
			result.push(map_tidal_artist_ref_with_starred(&cached, &starred));
		} else {
			result.push(map_tidal_artist_into_subsonic_with_starred(
				artist, &starred,
			));
		}
	}
	result
}

#[cfg(test)]
pub fn map_tidal_album_to_subsonic(
	album: &TidalAlbum,
	subsonic_ctx: Option<&SubsonicContext>,
	artists: Option<&[TidalArtist]>,
) -> Album {
	cache_album_if_missing(album);
	let starred_lookup = subsonic_ctx.map(SubsonicContext::starred_lookup);
	let starred_guard = match &starred_lookup {
		Some(lookup) => lookup.read(),
		None => StarredGuard::empty(),
	};
	map_tidal_album_ref_with_starred(album, &starred_guard, artists)
}

pub(crate) fn map_tidal_album_ref_with_starred(
	album: &TidalAlbum,
	starred: &StarredGuard<'_>,
	artists: Option<&[TidalArtist]>,
) -> Album {
	map_album(Cow::Borrowed(album), starred, artists)
}

pub(crate) fn map_tidal_album_into_subsonic_with_starred(
	album: TidalAlbum,
	starred: &StarredGuard<'_>,
	artists: Option<&[TidalArtist]>,
) -> Album {
	map_album(Cow::Owned(album), starred, artists)
}

fn map_album(
	album: Cow<'_, TidalAlbum>,
	starred: &StarredGuard<'_>,
	artists: Option<&[TidalArtist]>,
) -> Album {
	let release_date = album.release_date.as_deref();
	let mut result = Album {
		id: album.id.to_string(),
		is_dir: true,
		media_type: Cow::Borrowed("album"),
		song_count: album.number_of_tracks.unwrap_or(0),
		duration: album.duration.unwrap_or(0),
		created: format_date(release_date.or(album.stream_start_date.as_deref())),
		year: extract_year(release_date),
		release_date: release_date.and_then(ItemDate::parse),
		starred: starred.get(album.id).map(|d| format_date(Some(d))),
		explicit_status: album.explicit.and_then(explicit_status_cow),
		is_compilation: album.is_compilation,
		..Default::default()
	};
	if let Some(kind) = album
		.album_type
		.as_deref()
		.map(str::trim)
		.filter(|kind| !kind.is_empty())
	{
		let kind = match kind {
			"ALBUM" => "Album",
			"SINGLE" => "Single",
			"COMPILATION" => {
				result.is_compilation = Some(true);
				"Compilation"
			}
			kind => kind,
		};
		result.release_types.push(kind.to_owned());
	}
	if let Some(genre) = album.genre.as_deref() {
		result.add_genre(genre);
	}
	let (name, cover, version, refs) = match album {
		Cow::Borrowed(album) => (
			album.title.clone(),
			album.cover.clone(),
			album.version.clone(),
			credits(
				album.artists.as_deref().unwrap_or_default(),
				album.artist.as_ref(),
				artists,
			),
		),
		Cow::Owned(album) => (
			album.title,
			album.cover,
			album.version,
			credits(album.artists.unwrap_or_default(), album.artist, artists),
		),
	};
	result.name = name;
	result.cover_art = cover.unwrap_or_else(|| result.id.clone());
	result.version = version.filter(|v| !v.trim().is_empty());
	result.artist = display_artists(&refs);
	result.parent = refs.first().and_then(|a| a.id.clone());
	result.artist_id = result.parent.clone().unwrap_or_default();
	result.artists = refs;
	result
}

pub(crate) fn map_tidal_albums_batch(
	albums: impl IntoIterator<Item = TidalAlbum>,
	subsonic_ctx: &SubsonicContext,
	artists: Option<&[TidalArtist]>,
	cache_missing: bool,
) -> Vec<Album> {
	let iter = albums.into_iter();
	let mut result = Vec::with_capacity(iter.size_hint().0);
	let starred_lookup = subsonic_ctx.starred_lookup();
	let starred = starred_lookup.read();
	for album in iter {
		if cache_missing && !ALBUM_CACHE.contains_key(&album.id) {
			let cached = album.into_cached_arc();
			result.push(map_tidal_album_ref_with_starred(&cached, &starred, artists));
		} else {
			result.push(map_tidal_album_into_subsonic_with_starred(
				album, &starred, artists,
			));
		}
	}
	result
}

pub(crate) fn map_tidal_albums_ref_batch<A: Borrow<TidalAlbum>>(
	albums: impl IntoIterator<Item = A>,
	subsonic_ctx: &SubsonicContext,
	artists: Option<&[TidalArtist]>,
) -> Vec<Album> {
	let iter = albums.into_iter();
	let mut result = Vec::with_capacity(iter.size_hint().0);
	let starred_lookup = subsonic_ctx.starred_lookup();
	let starred = starred_lookup.read();
	for album in iter {
		result.push(map_tidal_album_ref_with_starred(
			album.borrow(),
			&starred,
			artists,
		));
	}
	result
}

#[cfg(test)]
pub fn map_tidal_track_to_subsonic(
	track: &TidalTrack,
	subsonic_ctx: Option<&SubsonicContext>,
	album_attrs: Option<&TidalAlbum>,
	artists: Option<&[TidalArtist]>,
) -> Song {
	cache_track_if_missing(track);
	let starred_lookup = subsonic_ctx.map(SubsonicContext::starred_lookup);
	let starred_guard = match &starred_lookup {
		Some(lookup) => lookup.read(),
		None => StarredGuard::empty(),
	};
	map_tidal_track_ref_with_starred(track, &starred_guard, album_attrs, artists)
}

pub(crate) fn map_tidal_track_ref_with_starred(
	track: &TidalTrack,
	starred: &StarredGuard<'_>,
	album_attrs: Option<&TidalAlbum>,
	artists: Option<&[TidalArtist]>,
) -> Song {
	map_track(Cow::Borrowed(track), starred, album_attrs, artists)
}

pub(crate) fn map_tidal_track_into_subsonic_with_starred(
	track: TidalTrack,
	starred: &StarredGuard<'_>,
	album_attrs: Option<&TidalAlbum>,
	artists: Option<&[TidalArtist]>,
) -> Song {
	map_track(Cow::Owned(track), starred, album_attrs, artists)
}

fn map_track(
	track: Cow<'_, TidalTrack>,
	starred: &StarredGuard<'_>,
	album_attrs: Option<&TidalAlbum>,
	artists: Option<&[TidalArtist]>,
) -> Song {
	let cached_album = if album_attrs.is_none()
		&& track.album.id > 0
		&& (track.album.artist.is_none() || track.album.release_date.is_none())
	{
		ALBUM_CACHE.get(&track.album.id)
	} else {
		None
	};
	let external_album = album_attrs.or(cached_album.as_deref());
	let album = external_album.unwrap_or(&track.album);
	let release_date = track
		.release_date
		.as_deref()
		.or(track.album.release_date.as_deref())
		.or(album.release_date.as_deref());
	let (content_type, suffix, bit_rate) = audio_format(&track);
	let mut track_id_buf = [0u8; 20];
	let track_id = format_i64_buf(track.id, &mut track_id_buf);
	let mut path = String::with_capacity(12 + track_id.len());
	path.push_str("tidal/track/");
	path.push_str(track_id);
	let mut song = Song {
		id: track_id.to_owned(),
		parent: album.id.to_string(),
		album_id: album.id.to_string(),
		track: track.track_number,
		year: extract_year(release_date),
		content_type: Cow::Borrowed(content_type),
		suffix: Cow::Borrowed(suffix),
		starred: starred.get(track.id).map(|d| format_date(Some(d))),
		duration: track.duration,
		bit_rate,
		path: Some(path),
		disc_number: track
			.disc_number
			.filter(|d| *d > 0)
			.or_else(|| (track.volume_number > 0).then_some(track.volume_number)),
		created: release_date
			.or(track.stream_start_date.as_deref())
			.map(|date| format_date(Some(date)))
			.filter(|date| !date.is_empty()),
		type_: Cow::Borrowed("music"),
		media_type: Cow::Borrowed("song"),
		explicit_status: explicit_status_cow(track.explicit),
		bpm: track
			.bpm
			.map(f64::round)
			.filter(|v| (1.0..=i32::MAX as f64).contains(v))
			.map(|v| v as i32),
		replay_gain: (track.replay_gain.is_some() || track.peak.is_some()).then_some(ReplayGain {
			track_gain: track.replay_gain,
			track_peak: track.peak,
			..Default::default()
		}),
		..Default::default()
	};
	if let Some(genre) = track.genre.as_deref().or(album.genre.as_deref()) {
		song.add_genre(genre);
	}
	let album_artists = album
		.artists
		.as_deref()
		.filter(|v| !v.is_empty())
		.or(track.album.artists.as_deref())
		.unwrap_or_default();
	song.album_artists = credits(
		album_artists,
		album.artist.as_ref().or(track.album.artist.as_ref()),
		None,
	)
	.into();
	if !song.album_artists.is_empty() {
		song.display_album_artist = Some(display_artists(&song.album_artists).into());
	}

	let (title, isrc, refs, embedded_album, contributors) = match track {
		Cow::Borrowed(t) => (
			t.title.clone(),
			t.isrc.clone(),
			credits(&t.artists, Some(&t.artist), artists),
			Cow::Borrowed(&t.album),
			t.contributors.as_deref().map(Cow::Borrowed),
		),
		Cow::Owned(t) => (
			t.title,
			t.isrc,
			credits(t.artists, Some(t.artist), artists),
			Cow::Owned(t.album),
			t.contributors.map(Cow::Owned),
		),
	};
	song.title = title;
	song.isrc = isrc.filter(|v| !v.trim().is_empty()).map(|s| [s]);
	song.artist = display_artists(&refs);
	song.artist_id = refs.first().and_then(|a| a.id.clone()).unwrap_or_default();
	song.artists = refs;
	let (title, cover) = match external_album.map(Cow::Borrowed).unwrap_or(embedded_album) {
		Cow::Borrowed(a) => (a.title.clone(), a.cover.clone()),
		Cow::Owned(a) => (a.title, a.cover),
	};
	song.album = title;
	song.cover_art = cover.unwrap_or_else(|| song.album_id.clone());
	if let Some(contributors) = contributors {
		for credit in contributors.iter() {
			add_contributor(&mut song, &credit.name, &credit.role, None);
		}
	}
	song
}

pub(crate) fn map_tidal_tracks_batch(
	tracks: impl IntoIterator<Item = TidalTrack>,
	subsonic_ctx: &SubsonicContext,
	album_attrs: Option<&TidalAlbum>,
	cache_missing: bool,
) -> Vec<Song> {
	let iter = tracks.into_iter();
	let mut result = Vec::with_capacity(iter.size_hint().0);
	let starred_lookup = subsonic_ctx.starred_lookup();
	let starred = starred_lookup.read();
	for track in iter {
		if cache_missing && !TRACK_CACHE.contains_key(&track.id) {
			let cached = track.into_cached_arc();
			result.push(map_tidal_track_ref_with_starred(
				&cached,
				&starred,
				album_attrs,
				None,
			));
		} else {
			result.push(map_tidal_track_into_subsonic_with_starred(
				track,
				&starred,
				album_attrs,
				None,
			));
		}
	}
	result
}

pub(crate) fn map_tidal_tracks_ref_batch<T: Borrow<TidalTrack>>(
	tracks: impl IntoIterator<Item = T>,
	subsonic_ctx: &SubsonicContext,
	album_attrs: Option<&TidalAlbum>,
) -> Vec<Song> {
	let iter = tracks.into_iter();
	let mut result = Vec::with_capacity(iter.size_hint().0);
	let starred_lookup = subsonic_ctx.starred_lookup();
	let starred = starred_lookup.read();
	for track in iter {
		result.push(map_tidal_track_ref_with_starred(
			track.borrow(),
			&starred,
			album_attrs,
			None,
		));
	}
	result
}

pub(crate) fn map_tidal_playlist_into_subsonic(
	playlist: TidalPlaylist,
	username: &str,
	user_id: Option<i64>,
) -> Playlist {
	let curated = matches!(
		playlist.playlist_type.as_deref(),
		Some("ARTIST" | "EDITORIAL" | "MIX" | "TIDAL")
	);
	let foreign = playlist
		.creator
		.as_ref()
		.zip(user_id)
		.is_some_and(|(creator, user)| creator.id > 0 && creator.id != user);
	let owner = match playlist.creator.and_then(|c| c.name) {
		Some(name) => Cow::Owned(name),
		None if curated => Cow::Borrowed("Tidal"),
		None if foreign => Cow::Borrowed("Unknown"),
		None => Cow::Owned(username.to_owned()),
	};
	Playlist {
		id: playlist.uuid,
		name: playlist.title,
		owner: Some(owner),
		public: playlist.public_playlist,
		readonly: curated || foreign,
		song_count: playlist.number_of_tracks,
		duration: playlist.duration,
		created: Cow::Owned(format_date(playlist.created.as_deref())),
		changed: playlist
			.last_updated
			.as_deref()
			.map(|date| format_date(Some(date)))
			.filter(|date| !date.is_empty()),
		cover_art: playlist
			.custom_image_url
			.or(playlist.square_image)
			.or(playlist.image)
			.filter(|reference| !reference.is_empty()),
		comment: playlist.description,
		entry: None,
	}
}

fn local_playlist_cover(id: String, visibility: &VisibilityPolicy) -> Option<String> {
	let track_id = id.parse::<i64>().ok()?;
	if track_id <= 0 || !visibility.allows_track_id(track_id) {
		return None;
	}
	let Some(track) = TRACK_CACHE.get(&track_id) else {
		return visibility.is_empty().then_some(id);
	};
	if !visibility.allows_track(&track) {
		return None;
	}
	track
		.album
		.cover
		.as_ref()
		.filter(|cover| !cover.is_empty())
		.cloned()
		.or(Some(id))
}

pub(crate) fn map_local_playlist_into_subsonic(
	playlist: LocalPlaylistWithCount,
	visibility: &VisibilityPolicy,
) -> Playlist {
	Playlist {
		id: playlist.id.to_string(),
		name: playlist.name,
		owner: Some(Cow::Owned(playlist.username)),
		public: Some(false),
		readonly: false,
		song_count: playlist.song_count as i32,
		duration: playlist.duration,
		created: Cow::Owned(playlist.created_at.to_rfc3339()),
		changed: Some(playlist.updated_at.to_rfc3339()),
		cover_art: playlist
			.first_track_id
			.and_then(|id| local_playlist_cover(id, visibility)),
		comment: playlist.comment,
		entry: None,
	}
}

pub fn dedupe_albums(albums: impl IntoIterator<Item = TidalAlbum>) -> Vec<TidalAlbum> {
	let iter = albums.into_iter();
	let mut map: HashMap<(String, i64), TidalAlbum> = HashMap::with_capacity(iter.size_hint().0);

	for mut album in iter {
		let is_atmos = album
			.media_metadata
			.as_ref()
			.and_then(|m| m.tags.as_deref())
			.is_some_and(|tags| tags.iter().any(|t| t == "DOLBY_ATMOS"));

		if is_atmos && !album.title.starts_with("[DA]") {
			album.title.insert_str(0, "[DA] ");
		}

		let artist_id = album.artist.as_ref().map(|a| a.id).unwrap_or(0);
		let key = (album.title.trim().to_lowercase(), artist_id);

		let get_rank = |a: &TidalAlbum| match a.audio_quality.as_deref() {
			Some("HI_RES_LOSSLESS") => 4,
			Some("LOSSLESS") => 3,
			Some("HIGH") => 2,
			Some("LOW") => 1,
			_ => 0,
		};

		match map.entry(key) {
			std::collections::hash_map::Entry::Occupied(mut entry) => {
				let new_rank = get_rank(&album);
				let old_rank = get_rank(entry.get());

				let should_replace = if new_rank != old_rank {
					new_rank > old_rank
				} else {
					album.explicit == Some(true) && entry.get().explicit != Some(true)
				};

				if should_replace {
					entry.insert(album);
				}
			}
			std::collections::hash_map::Entry::Vacant(entry) => {
				entry.insert(album);
			}
		}
	}

	map.into_values().collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::models::entities::MediaMetadata;

	#[test]
	fn test_format_date_variations() {
		assert_eq!(
			format_date(Some("2023-05-15T12:00:00Z")),
			"2023-05-15T12:00:00+00:00"
		);
		assert_eq!(format_date(Some("2023-05-15")), "2023-05-15T00:00:00+00:00");
		assert_eq!(format_date(Some("2023-05")), "2023-05-01T00:00:00+00:00");
		assert_eq!(format_date(Some("2023")), "2023-01-01T00:00:00+00:00");
		assert_eq!(format_date(Some("2023-02-30")), "");
		assert_eq!(format_date(Some("2023-13")), "");
		assert_eq!(format_date(Some("")), "");
		assert_eq!(format_date(None), "");
		assert_eq!(format_date(Some("invalid-date")), "");
	}

	#[test]
	fn test_extract_year_variations() {
		assert_eq!(extract_year(Some("2023-05-15T12:00:00Z")), Some(2023));
		assert_eq!(extract_year(Some("2020-01-01")), Some(2020));
		assert_eq!(extract_year(Some("1999")), Some(1999));
		assert_eq!(extract_year(Some("invalid")), None);
		assert_eq!(extract_year(Some("aééé")), None);
		assert_eq!(extract_year(None), None);
	}

	#[test]
	fn test_format_i64_buf_edge_cases() {
		let mut buf = [0u8; 20];
		assert_eq!(format_i64_buf(0, &mut buf), "0");
		assert_eq!(format_i64_buf(42, &mut buf), "42");
		assert_eq!(format_i64_buf(-42, &mut buf), "-42");
		assert_eq!(format_i64_buf(i64::MAX, &mut buf), i64::MAX.to_string());
		assert_eq!(format_i64_buf(i64::MIN, &mut buf), i64::MIN.to_string());
	}

	#[test]
	fn catalog_fields_survive_json_and_xml_directory_serialization()
	-> Result<(), Box<dyn std::error::Error>> {
		use crate::api::subsonic::models::{Child, Directory, SubsonicResponseWrapper};

		let track: TidalTrack = serde_json::from_str(
			r#"{
			"id": 113, "title": "Song & Title", "bpm": 123.6, "isrc": "TEST0001",
			"volumeNumber": 3, "replayGain": -7.4, "peak": 0.87,
			"artist": {"id": 12,"name": "One"},
			"artists": [{"id": 12, "name": "One"}, {"id": 13, "name": "Two"}],
			"contributors": [{"role": "Composer", "name": "Two"}],
			"mediaMetadata": {"tags": ["HIRES_LOSSLESS"]},
			"album": {
				"id": 114, "title": "Record", "version": "Limited", "genre": "Jazz",
				"type": "EP", "numberOfTracks": 4, "releaseDate": "2012-02-29",
				"artists": [{"id": 15, "name": "Three"}]
			}
		}"#,
		)?;
		let starred = StarredGuard::empty();
		let mut song = map_tidal_track_ref_with_starred(&track, &starred, None, None);
		let album = map_tidal_album_ref_with_starred(&track.album, &starred, None);
		let owned = map_tidal_track_into_subsonic_with_starred(track, &starred, None, None);
		assert_eq!(serde_json::to_value(&song)?, serde_json::to_value(&owned)?);
		add_contributor(&mut song, "Two", "composer", Some("13"));
		add_contributor(&mut song, "Four", "Composer", Some("14"));
		song.add_genre("jazz");
		song.add_genre("Fusion");
		let mut wrapper = SubsonicResponseWrapper::ok();
		wrapper.response.directory = Some(Directory {
			id: Cow::Borrowed("1"),
			name: Cow::Borrowed("Catalog"),
			parent: None,
			child: Some(vec![
				Child::from_album(album, "15"),
				Child::from_song(song, "114"),
			]),
			..Default::default()
		});
		let json = serde_json::to_value(&wrapper.response)?;
		let album = &json["directory"]["child"][0];
		assert_eq!(album["@album"], "Record");
		assert_eq!(album["@title"], album["@name"]);
		assert_eq!(album["@songCount"], 4);
		assert_eq!(album["@version"], "Limited");
		assert_eq!(album["releaseTypes"][0], "EP");
		assert_eq!(album["releaseDate"]["@day"], 29);
		assert_eq!(album["@displayArtist"], "Three");
		assert_eq!(album["albumArtists"][0]["@id"], "15");
		let song = &json["directory"]["child"][1];
		assert_eq!(song["@mediaType"], "song");
		assert_eq!(song["@bpm"], 124);
		assert_eq!(song["@discNumber"], 3);
		assert_eq!(song["@sortName"], "Song & Title");
		assert_eq!(song["@displayArtist"], "One, Two");
		assert_eq!(song["@displayAlbumArtist"], "Three");
		assert_eq!(song["artists"][1]["@id"], "13");
		assert_eq!(song["isrc"][0], "TEST0001");
		assert_eq!(song["contributors"][0]["artist"]["@id"], "13");
		assert_eq!(song["@displayComposer"], "Two, Four");
		assert_eq!(song["@genre"], "Jazz");
		assert_eq!(song["genres"][1]["@name"], "Fusion");
		assert_eq!(song["replayGain"]["@trackGain"], -7.4);
		assert!(song.get("@playCount").is_none());
		assert!(song.get("@size").is_none());
		let xml = quick_xml::se::to_string(&wrapper.response)?;
		assert!(xml.contains(r#"sortName="Song &amp; Title""#), "{xml}");
		assert!(xml.contains(r#"genre="Jazz""#), "{xml}");
		assert!(xml.contains(r#"<genres name="Fusion"/>"#), "{xml}");
		assert!(
			xml.contains(r#"<albumArtists id="15" name="Three"/>"#),
			"{xml}"
		);
		assert!(xml.contains(r#"<isrc>TEST0001</isrc>"#), "{xml}");
		Ok(())
	}

	#[test]
	fn stream_availability_is_not_the_release_year() {
		let track = TidalTrack {
			stream_start_date: Some("2024-06-20T00:00:00Z".into()),
			..Default::default()
		};
		let song = map_tidal_track_ref_with_starred(&track, &StarredGuard::empty(), None, None);
		assert!(song.year.is_none());
		assert!(
			song.created
				.as_deref()
				.is_some_and(|date| date.starts_with("2024-06-20"))
		);
	}

	#[test]
	fn omits_unavailable_tags_and_preserves_partial_release_dates() {
		let track = TidalTrack {
			bpm: Some(f64::NAN),
			isrc: Some(String::new()),
			media_metadata: Some(MediaMetadata {
				tags: Some(vec!["DOLBY_ATMOS".to_owned()]),
			}),
			..Default::default()
		};
		let song = map_tidal_track_ref_with_starred(&track, &StarredGuard::empty(), None, None);
		assert!(song.genres.is_empty());
		assert!(song.isrc.is_none());
		assert!(song.bpm.is_none());
		assert!(song.disc_number.is_none());
		assert!(song.created.is_none());
		assert!(ItemDate::parse("2021-02-29").is_none());
		assert!(ItemDate::parse("2020-15").is_none());
		assert_eq!(
			ItemDate::parse("1999-02"),
			Some(ItemDate {
				year: 1999,
				month: Some(2),
				day: None,
			})
		);
		assert_eq!(
			ItemDate::parse("1999"),
			Some(ItemDate {
				year: 1999,
				month: None,
				day: None,
			})
		);
	}

	#[tokio::test]
	async fn test_map_tidal_artist_to_subsonic() {
		let artist = TidalArtist {
			id: 101,
			name: "Test Artist".to_string(),
			picture: Some("aaaa-bbbb-cccc".to_string()),
			..Default::default()
		};

		let mapped = map_tidal_artist_to_subsonic(&artist, None);
		assert_eq!(mapped.id, "101");
		assert_eq!(mapped.name, "Test Artist");
		assert_eq!(mapped.cover_art, "aaaa-bbbb-cccc");
		assert_eq!(
			mapped.artist_image_url,
			Some("https://resources.tidal.com/images/aaaa/bbbb/cccc/750x750.jpg".to_string())
		);

		let owned_mapped =
			map_tidal_artist_into_subsonic_with_starred(artist, &StarredGuard::empty());
		assert_eq!(owned_mapped.id, mapped.id);
		assert_eq!(owned_mapped.name, mapped.name);
		assert_eq!(owned_mapped.cover_art, mapped.cover_art);
		assert_eq!(owned_mapped.artist_image_url, mapped.artist_image_url);
	}

	#[tokio::test]
	async fn test_map_tidal_album_to_subsonic() {
		let album = TidalAlbum {
			id: 202,
			title: "Greatest Hits".to_string(),
			release_date: Some("2022-10-10".to_string()),
			explicit: Some(true),
			number_of_tracks: Some(12),
			duration: Some(3600),
			artist: Some(TidalArtist {
				id: 101,
				name: "Test Artist".to_string(),
				..Default::default()
			}),
			..Default::default()
		};

		let mapped = map_tidal_album_to_subsonic(&album, None, None);
		assert_eq!(mapped.id, "202");
		assert_eq!(mapped.name, "Greatest Hits");
		assert_eq!(mapped.artist, "Test Artist");
		assert_eq!(mapped.artist_id, "101");
		assert_eq!(mapped.song_count, 12);
		assert_eq!(mapped.year, Some(2022));
		assert_eq!(mapped.explicit_status.as_deref(), Some("explicit"));

		let owned_mapped =
			map_tidal_album_into_subsonic_with_starred(album, &StarredGuard::empty(), None);
		assert_eq!(owned_mapped.id, mapped.id);
		assert_eq!(owned_mapped.name, mapped.name);
		assert_eq!(owned_mapped.artist, mapped.artist);
		assert_eq!(owned_mapped.artist_id, mapped.artist_id);
		assert_eq!(owned_mapped.explicit_status, mapped.explicit_status);
	}

	#[tokio::test]
	async fn test_map_tidal_track_replay_gain() {
		let track = TidalTrack {
			id: 401,
			replay_gain: Some(-8.6),
			peak: Some(0.98),
			..Default::default()
		};
		let gain = map_tidal_track_to_subsonic(&track, None, None, None)
			.replay_gain
			.expect("replay gain mapped");
		assert_eq!(gain.track_gain, Some(-8.6));
		assert_eq!(gain.album_gain, None);
		assert_eq!(gain.track_peak, Some(0.98));

		let none = TidalTrack {
			id: 402,
			..Default::default()
		};
		assert!(
			map_tidal_track_to_subsonic(&none, None, None, None)
				.replay_gain
				.is_none()
		);
	}

	#[tokio::test]
	async fn test_map_tidal_track_bitrate_and_atmos() {
		let track_hi_res = TidalTrack {
			id: 301,
			title: "Hi-Res Track".to_string(),
			duration: 200,
			track_number: 1,
			explicit: false,
			audio_quality: Some("HI_RES_LOSSLESS".to_string()),
			artist: TidalArtist {
				id: 101,
				name: "Artist".to_string(),
				..Default::default()
			},
			album: TidalAlbum {
				id: 202,
				title: "Album".to_string(),
				..Default::default()
			},
			media_metadata: Some(MediaMetadata {
				tags: Some(vec!["DOLBY_ATMOS".to_string()]),
			}),
			..Default::default()
		};

		let mapped = map_tidal_track_to_subsonic(&track_hi_res, None, None, None);
		assert_eq!(mapped.bit_rate, 9216);
		assert_eq!(mapped.content_type, "audio/mp4");
		assert_eq!(mapped.suffix, "m4a");
		assert_eq!(mapped.path.as_deref(), Some("tidal/track/301"));

		let owned_mapped = map_tidal_track_into_subsonic_with_starred(
			track_hi_res,
			&StarredGuard::empty(),
			None,
			None,
		);
		assert_eq!(owned_mapped.id, mapped.id);
		assert_eq!(owned_mapped.title, mapped.title);
		assert_eq!(owned_mapped.album, mapped.album);
		assert_eq!(owned_mapped.artist, mapped.artist);
		assert!(owned_mapped.genres.is_empty());
		assert_eq!(owned_mapped.path, mapped.path);

		let track_low = TidalTrack {
			id: 302,
			audio_quality: Some("LOW".to_string()),
			artist: TidalArtist {
				id: 101,
				name: "Artist".to_string(),
				..Default::default()
			},
			album: TidalAlbum {
				id: 202,
				title: "Album".to_string(),
				..Default::default()
			},
			..Default::default()
		};

		let mapped_low = map_tidal_track_to_subsonic(&track_low, None, None, None);
		assert_eq!(mapped_low.bit_rate, 96);
		assert_eq!(mapped_low.content_type, "audio/mp4");
		assert_eq!(mapped_low.suffix, "m4a");
	}

	#[test]
	fn test_dedupe_albums_quality_and_atmos() {
		let artist = TidalArtist {
			id: 10,
			name: "Artist 1".to_string(),
			..Default::default()
		};

		let album_low = TidalAlbum {
			id: 1,
			title: "Same Album".to_string(),
			audio_quality: Some("LOW".to_string()),
			artist: Some(artist.clone()),
			..Default::default()
		};

		let album_lossless = TidalAlbum {
			id: 2,
			title: "Same Album".to_string(),
			audio_quality: Some("LOSSLESS".to_string()),
			artist: Some(artist.clone()),
			..Default::default()
		};

		let album_atmos = TidalAlbum {
			id: 3,
			title: "Atmos Album".to_string(),
			audio_quality: Some("HI_RES_LOSSLESS".to_string()),
			artist: Some(artist.clone()),
			media_metadata: Some(MediaMetadata {
				tags: Some(vec!["DOLBY_ATMOS".to_string()]),
			}),
			..Default::default()
		};

		let deduped = dedupe_albums(vec![album_low, album_lossless, album_atmos]);
		assert_eq!(deduped.len(), 2);

		let same_album = deduped
			.iter()
			.find(|a| a.title == "Same Album")
			.expect("Same Album should exist");
		assert_eq!(same_album.id, 2);

		let atmos_album = deduped
			.iter()
			.find(|a| a.title.contains("Atmos Album"))
			.expect("Atmos album should exist");
		assert_eq!(atmos_album.title, "[DA] Atmos Album");
	}

	#[test]
	fn test_map_tidal_playlist_to_subsonic() {
		let playlist = TidalPlaylist {
			uuid: "pl-123".to_string(),
			title: "Synthwave Beats".to_string(),
			number_of_tracks: 15,
			public_playlist: Some(true),
			duration: 2700,
			description: Some("Retro vibes".to_string()),
			created: Some("2021-04-01T10:00:00Z".to_string()),
			last_updated: Some("2021-04-02T10:00:00Z".to_string()),
			custom_image_url: Some("http://example.com/cover.jpg".to_string()),
			..Default::default()
		};

		let mapped = map_tidal_playlist_into_subsonic(playlist, "DJ Synth", Some(42));
		assert_eq!(mapped.id, "pl-123");
		assert_eq!(mapped.name, "Synthwave Beats");
		assert_eq!(mapped.owner.as_deref(), Some("DJ Synth"));
		assert_eq!(mapped.song_count, 15);
		assert_eq!(mapped.duration, 2700);
		assert_eq!(
			mapped.cover_art.as_deref(),
			Some("http://example.com/cover.jpg")
		);
		assert_eq!(mapped.comment.as_deref(), Some("Retro vibes"));

		assert_eq!(mapped.public, Some(true));
		assert!(!mapped.readonly);
	}

	#[test]
	fn editorial_and_other_users_playlists_are_readonly() {
		for raw in [
			r#"{"type":"EDITORIAL","publicPlaylist":true}"#,
			r#"{"type":"USER","publicPlaylist":true,"creator":{"id":24}}"#,
		] {
			let playlist = serde_json::from_str(raw).expect("Tidal playlist");
			let mapped = map_tidal_playlist_into_subsonic(playlist, "alice", Some(42));
			assert!(mapped.readonly);
			assert_eq!(mapped.public, Some(true));
			assert_ne!(mapped.owner.as_deref(), Some("alice"));
		}
	}

	#[test]
	fn test_map_local_playlist_to_subsonic() {
		let local_pl = LocalPlaylistWithCount {
			id: uuid::Uuid::nil(),
			username: "alice".to_string(),
			name: "Local Favorites".to_string(),
			comment: Some("My collection".to_string()),
			created_at: chrono::DateTime::UNIX_EPOCH,
			updated_at: chrono::DateTime::UNIX_EPOCH,
			song_count: 8,
			duration: 1600,
			first_track_id: Some("410000001".into()),
		};

		let mapped = map_local_playlist_into_subsonic(local_pl, &VisibilityPolicy::default());
		assert_eq!(mapped.id, "00000000-0000-0000-0000-000000000000");
		assert_eq!(mapped.name, "Local Favorites");
		assert_eq!(mapped.owner.as_deref(), Some("alice"));
		assert_eq!(mapped.song_count, 8);
		assert_eq!(mapped.duration, 1600);

		assert_eq!(mapped.public, Some(false));
		assert!(!mapped.readonly);
		assert_eq!(mapped.cover_art.as_deref(), Some("410000001"));
		assert!(
			local_playlist_cover("410000001".into(), &VisibilityPolicy::new([12], [], []))
				.is_none()
		);
	}
}
