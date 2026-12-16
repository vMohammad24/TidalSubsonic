use crate::api::subsonic::middleware::{StarredGuard, SubsonicContext};
use crate::api::subsonic::models::{Album, Artist, Playlist, ReplayGain, Song};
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

fn format_date(date_str: Option<&str>) -> String {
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

fn extract_track_tag_and_atmos(track: &TidalTrack) -> (String, bool) {
	let mut tag = String::new();
	let mut is_mpeg = false;
	if let Some(tags) = track
		.media_metadata
		.as_ref()
		.and_then(|m| m.tags.as_deref())
	{
		if !tags.is_empty() {
			tag.reserve(tags.len().saturating_mul(3));
		}
		for (i, t) in tags.iter().enumerate() {
			if t == "DOLBY_ATMOS" {
				is_mpeg = true;
			}
			if i > 0 {
				tag.push('|');
			}
			let mut words = t
				.split(|c: char| c == '_' || c.is_whitespace())
				.filter(|w| !w.is_empty());
			if let (Some(w1), Some(w2)) = (words.next(), words.next()) {
				if let Some(c) = w1.chars().next() {
					tag.push(c);
				}
				if let Some(c) = w2.chars().next() {
					tag.push(c);
				}
				for w in words {
					if let Some(c) = w.chars().next() {
						tag.push(c);
					}
				}
			} else {
				for c in t.chars().take(2) {
					tag.push(c);
				}
			}
		}
	}
	(tag, is_mpeg)
}

#[inline]
fn resolve_track_bit_rate(audio_quality: Option<&str>) -> i32 {
	match audio_quality {
		Some("LOW") => 96,
		Some("HIGH") => 320,
		Some("LOSSLESS") => 1411,
		Some("HI_RES") | Some("HI_RES_LOSSLESS") => 9216,
		_ => 320,
	}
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
		user_rating: Some(0),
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
		user_rating: Some(0),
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
	let primary_artist = artists
		.and_then(|a| a.first())
		.or(album.artist.as_ref())
		.or_else(|| album.artists.as_ref().and_then(|a| a.first()));

	let primary_artist_name = primary_artist
		.map(|a| a.name.as_str())
		.unwrap_or("Unknown Artist")
		.to_string();

	let mut artist_id_buf = [0u8; 20];
	let primary_artist_id = primary_artist
		.map(|a| format_i64_buf(a.id, &mut artist_id_buf).to_string())
		.unwrap_or_default();

	let mut album_id_buf = [0u8; 20];
	let album_id_str = format_i64_buf(album.id, &mut album_id_buf);
	let cover_art_id = album
		.cover
		.clone()
		.unwrap_or_else(|| album_id_str.to_string());

	let album_title = album.title.clone();
	let release_date = album.release_date.as_deref();

	Album {
		id: album_id_str.to_string(),
		is_dir: true,
		name: album_title.clone(),
		title: Some(album_title),
		artist: primary_artist_name,
		artist_id: primary_artist_id,
		cover_art: cover_art_id,
		song_count: album.number_of_tracks.unwrap_or(0),
		duration: album.duration.unwrap_or(0),
		created: format_date(release_date),
		year: extract_year(release_date),
		starred: starred.get(album.id).map(|d| format_date(Some(d))),
		explicit_status: explicit_status_cow(album.explicit.unwrap_or(false)),
		song: None,
	}
}

pub(crate) fn map_tidal_album_into_subsonic_with_starred(
	album: TidalAlbum,
	starred: &StarredGuard<'_>,
	artists: Option<&[TidalArtist]>,
) -> Album {
	let mut artist_id_buf = [0u8; 20];
	let (primary_artist_name, primary_artist_id) =
		if let Some(first) = artists.and_then(|a| a.first()) {
			(
				first.name.clone(),
				format_i64_buf(first.id, &mut artist_id_buf).to_string(),
			)
		} else if let Some(primary) = album.artist {
			(
				primary.name,
				format_i64_buf(primary.id, &mut artist_id_buf).to_string(),
			)
		} else if let Some(first) = album.artists.and_then(|mut list| {
			if list.is_empty() {
				None
			} else {
				Some(list.swap_remove(0))
			}
		}) {
			(
				first.name,
				format_i64_buf(first.id, &mut artist_id_buf).to_string(),
			)
		} else {
			("Unknown Artist".to_string(), String::new())
		};

	let mut album_id_buf = [0u8; 20];
	let album_id_str = format_i64_buf(album.id, &mut album_id_buf);
	let cover_art_id = album.cover.unwrap_or_else(|| album_id_str.to_string());

	let release_date = album.release_date.as_deref();
	let created = format_date(release_date);
	let year = extract_year(release_date);
	let title = Some(album.title.clone());

	Album {
		id: album_id_str.to_string(),
		is_dir: true,
		name: album.title,
		title,
		artist: primary_artist_name,
		artist_id: primary_artist_id,
		cover_art: cover_art_id,
		song_count: album.number_of_tracks.unwrap_or(0),
		duration: album.duration.unwrap_or(0),
		created,
		year,
		starred: starred.get(album.id).map(|d| format_date(Some(d))),
		explicit_status: explicit_status_cow(album.explicit.unwrap_or(false)),
		song: None,
	}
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
	let resolved_album = album_attrs.unwrap_or(&track.album);

	let primary_artist = artists
		.and_then(|a| a.first())
		.or_else(|| track.artists.first())
		.unwrap_or(&track.artist);

	let mut artist_id_buf = [0u8; 20];
	let primary_artist_id = format_i64_buf(primary_artist.id, &mut artist_id_buf).to_string();

	let mut album_id_buf = [0u8; 20];
	let album_id_str = format_i64_buf(resolved_album.id, &mut album_id_buf);
	let cover_art_id = resolved_album
		.cover
		.clone()
		.unwrap_or_else(|| album_id_str.to_string());

	let date_value = track
		.release_date
		.as_deref()
		.or(track.stream_start_date.as_deref());
	let year =
		extract_year(date_value).or_else(|| extract_year(resolved_album.release_date.as_deref()));
	let created = format_date(date_value.or(resolved_album.release_date.as_deref()));

	let bit_rate = resolve_track_bit_rate(track.audio_quality.as_deref());
	let (tag, is_mpeg) = extract_track_tag_and_atmos(track);

	let mut track_id_buf = [0u8; 20];
	let track_id_str = format_i64_buf(track.id, &mut track_id_buf);
	let mut path = String::with_capacity(12 + track_id_str.len());
	path.push_str("tidal/track/");
	path.push_str(track_id_str);

	Song {
		id: track_id_str.to_string(),
		parent: album_id_str.to_string(),
		is_dir: false,
		title: track.title.clone(),
		album: resolved_album.title.clone(),
		artist: primary_artist.name.clone(),
		track: track.track_number,
		year,
		genre: Some(tag),
		cover_art: cover_art_id,
		size: 0,
		content_type: Cow::Borrowed(if is_mpeg { "audio/mp4" } else { "audio/flac" }),
		suffix: Cow::Borrowed(if is_mpeg { "m4a" } else { "flac" }),
		starred: starred.get(track.id).map(|d| format_date(Some(d))),
		duration: track.duration,
		bit_rate,
		path: Some(path),
		play_count: Some(0),
		disc_number: Some(track.disc_number.unwrap_or(1)),
		created: Some(created),
		album_id: album_id_str.to_string(),
		artist_id: primary_artist_id,
		type_: Cow::Borrowed("music"),
		explicit_status: explicit_status_cow(track.explicit),
		is_video: false,
		replay_gain: (track.replay_gain.is_some() || track.peak.is_some()).then_some(ReplayGain {
			track_gain: None,
			track_peak: track.peak,
			album_gain: track.replay_gain,
		}),
	}
}

pub(crate) fn map_tidal_track_into_subsonic_with_starred(
	track: TidalTrack,
	starred: &StarredGuard<'_>,
	album_attrs: Option<&TidalAlbum>,
	artists: Option<&[TidalArtist]>,
) -> Song {
	let bit_rate = resolve_track_bit_rate(track.audio_quality.as_deref());
	let (tag, is_mpeg) = extract_track_tag_and_atmos(&track);

	let date_value = track
		.release_date
		.as_deref()
		.or(track.stream_start_date.as_deref());
	let resolved_album_ref = album_attrs.unwrap_or(&track.album);
	let year = extract_year(date_value)
		.or_else(|| extract_year(resolved_album_ref.release_date.as_deref()));
	let created = format_date(date_value.or(resolved_album_ref.release_date.as_deref()));

	let mut artist_id_buf = [0u8; 20];
	let (primary_artist_name, primary_artist_id) =
		if let Some(first) = artists.and_then(|a| a.first()) {
			(
				first.name.clone(),
				format_i64_buf(first.id, &mut artist_id_buf).to_string(),
			)
		} else if !track.artists.is_empty() {
			let mut track_artists = track.artists;
			let first = track_artists.swap_remove(0);
			(
				first.name,
				format_i64_buf(first.id, &mut artist_id_buf).to_string(),
			)
		} else {
			(
				track.artist.name,
				format_i64_buf(track.artist.id, &mut artist_id_buf).to_string(),
			)
		};

	let mut album_id_buf = [0u8; 20];
	let (album_id_str, album_name, cover_art_id) = if let Some(ext_album) = album_attrs {
		let id_str = format_i64_buf(ext_album.id, &mut album_id_buf);
		(
			id_str,
			ext_album.title.clone(),
			ext_album
				.cover
				.clone()
				.unwrap_or_else(|| id_str.to_string()),
		)
	} else {
		let id_str = format_i64_buf(track.album.id, &mut album_id_buf);
		(
			id_str,
			track.album.title,
			track.album.cover.unwrap_or_else(|| id_str.to_string()),
		)
	};

	let mut track_id_buf = [0u8; 20];
	let track_id_str = format_i64_buf(track.id, &mut track_id_buf);
	let mut path = String::with_capacity(12 + track_id_str.len());
	path.push_str("tidal/track/");
	path.push_str(track_id_str);

	Song {
		id: track_id_str.to_string(),
		parent: album_id_str.to_string(),
		is_dir: false,
		title: track.title,
		album: album_name,
		artist: primary_artist_name,
		track: track.track_number,
		year,
		genre: Some(tag),
		cover_art: cover_art_id,
		size: 0,
		content_type: Cow::Borrowed(if is_mpeg { "audio/mp4" } else { "audio/flac" }),
		suffix: Cow::Borrowed(if is_mpeg { "m4a" } else { "flac" }),
		starred: starred.get(track.id).map(|d| format_date(Some(d))),
		duration: track.duration,
		bit_rate,
		path: Some(path),
		play_count: Some(0),
		disc_number: Some(track.disc_number.unwrap_or(1)),
		created: Some(created),
		album_id: album_id_str.to_string(),
		artist_id: primary_artist_id,
		type_: Cow::Borrowed("music"),
		explicit_status: explicit_status_cow(track.explicit),
		is_video: false,
		replay_gain: (track.replay_gain.is_some() || track.peak.is_some()).then_some(ReplayGain {
			track_gain: None,
			track_peak: track.peak,
			album_gain: track.replay_gain,
		}),
	}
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

#[cfg(test)]
pub fn map_tidal_playlist_to_subsonic(
	playlist: &TidalPlaylist,
	owner_name: Option<&str>,
) -> Playlist {
	let owner = match playlist
		.creator
		.as_ref()
		.and_then(|c| c.name.as_deref())
		.or(owner_name)
	{
		Some(name) => Some(Cow::Owned(name.to_string())),
		None => Some(Cow::Borrowed("Unknown")),
	};

	Playlist {
		id: playlist.uuid.clone(),
		name: playlist.title.clone(),
		owner,
		public: Some(false),
		song_count: playlist.number_of_tracks,
		duration: playlist.duration,
		created: Cow::Owned(format_date(playlist.created.as_deref())),
		changed: Some(format_date(playlist.last_updated.as_deref())),
		cover_art: Some(
			playlist
				.custom_image_url
				.as_deref()
				.or(playlist.square_image.as_deref())
				.or(playlist.image.as_deref())
				.unwrap_or_default()
				.to_string(),
		),
		comment: playlist.description.clone(),
		entry: None,
	}
}

pub(crate) fn map_tidal_playlist_into_subsonic(
	playlist: TidalPlaylist,
	owner_name: Option<&str>,
) -> Playlist {
	let owner = match playlist.creator.and_then(|c| c.name) {
		Some(name) => Some(Cow::Owned(name)),
		None => match owner_name {
			Some(name) => Some(Cow::Owned(name.to_string())),
			None => Some(Cow::Borrowed("Unknown")),
		},
	};
	let cover_art = playlist
		.custom_image_url
		.or(playlist.square_image)
		.or(playlist.image)
		.unwrap_or_default();

	Playlist {
		id: playlist.uuid,
		name: playlist.title,
		owner,
		public: Some(false),
		song_count: playlist.number_of_tracks,
		duration: playlist.duration,
		created: Cow::Owned(format_date(playlist.created.as_deref())),
		changed: Some(format_date(playlist.last_updated.as_deref())),
		cover_art: Some(cover_art),
		comment: playlist.description,
		entry: None,
	}
}

#[cfg(test)]
pub fn map_local_playlist_to_subsonic(playlist: &LocalPlaylistWithCount) -> Playlist {
	Playlist {
		id: playlist.id.to_string(),
		name: playlist.name.clone(),
		owner: Some(Cow::Owned(playlist.username.clone())),
		public: Some(false),
		song_count: playlist.song_count as i32,
		duration: playlist.duration,
		created: Cow::Owned(playlist.created_at.to_rfc3339()),
		changed: Some(playlist.updated_at.to_rfc3339()),
		cover_art: None,
		comment: playlist.comment.clone(),
		entry: None,
	}
}

pub(crate) fn map_local_playlist_into_subsonic(playlist: LocalPlaylistWithCount) -> Playlist {
	Playlist {
		id: playlist.id.to_string(),
		name: playlist.name,
		owner: Some(Cow::Owned(playlist.username)),
		public: Some(false),
		song_count: playlist.song_count as i32,
		duration: playlist.duration,
		created: Cow::Owned(playlist.created_at.to_rfc3339()),
		changed: Some(playlist.updated_at.to_rfc3339()),
		cover_art: None,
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
	fn test_extract_track_tag_and_atmos_matches_legacy_rules() {
		let track = TidalTrack {
			media_metadata: Some(MediaMetadata {
				tags: Some(vec![
					"LOSSLESS".to_string(),
					"HIRES_LOSSLESS".to_string(),
					"DOLBY_ATMOS".to_string(),
					"A_B_C".to_string(),
				]),
			}),
			..Default::default()
		};
		let (tag, is_mpeg) = extract_track_tag_and_atmos(&track);
		assert_eq!(tag, "LO|HL|DA|ABC");
		assert!(is_mpeg);

		let empty_track = TidalTrack::default();
		let (empty_tag, empty_mpeg) = extract_track_tag_and_atmos(&empty_track);
		assert_eq!(empty_tag, "");
		assert!(!empty_mpeg);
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
		assert_eq!(owned_mapped.title, mapped.title);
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
		assert_eq!(gain.track_gain, None);
		assert_eq!(gain.album_gain, Some(-8.6));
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
		assert_eq!(owned_mapped.genre, mapped.genre);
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
		assert_eq!(mapped_low.content_type, "audio/flac");
		assert_eq!(mapped_low.suffix, "flac");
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
			duration: 2700,
			description: Some("Retro vibes".to_string()),
			created: Some("2021-04-01T10:00:00Z".to_string()),
			last_updated: Some("2021-04-02T10:00:00Z".to_string()),
			custom_image_url: Some("http://example.com/cover.jpg".to_string()),
			..Default::default()
		};

		let mapped = map_tidal_playlist_to_subsonic(&playlist, Some("DJ Synth"));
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

		let owned = map_tidal_playlist_into_subsonic(playlist, Some("DJ Synth"));
		assert_eq!(owned.id, mapped.id);
		assert_eq!(owned.name, mapped.name);
		assert_eq!(owned.owner, mapped.owner);
		assert_eq!(owned.cover_art, mapped.cover_art);
		assert_eq!(owned.comment, mapped.comment);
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
		};

		let mapped = map_local_playlist_to_subsonic(&local_pl);
		assert_eq!(mapped.id, "00000000-0000-0000-0000-000000000000");
		assert_eq!(mapped.name, "Local Favorites");
		assert_eq!(mapped.owner.as_deref(), Some("alice"));
		assert_eq!(mapped.song_count, 8);
		assert_eq!(mapped.duration, 1600);

		let owned = map_local_playlist_into_subsonic(local_pl);
		assert_eq!(owned.id, mapped.id);
		assert_eq!(owned.name, mapped.name);
		assert_eq!(owned.owner, mapped.owner);
		assert_eq!(owned.comment, mapped.comment);
	}
}
