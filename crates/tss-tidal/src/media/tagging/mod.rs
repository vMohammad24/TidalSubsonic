pub mod flac;
pub mod mp4;

use std::borrow::Cow;
use std::path::Path;

use bytes::Bytes;

use crate::models::{Album, Lyrics, PlaybackInfo, Track, TrackContributor};

pub use flac::{embed_flac_metadata, split_flac_metadata};
pub use mp4::build_mp4_userdata;

pub const DEFAULT_TAG_VENDOR: &str = "tss-tidal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFormat {
	Flac,
	Mp4,
}

impl AudioFormat {
	pub fn from_content_type(content_type: &str) -> Option<Self> {
		if contains_ascii_ignore_case(content_type, b"flac") {
			Some(Self::Flac)
		} else if contains_ascii_ignore_case(content_type, b"mp4")
			|| contains_ascii_ignore_case(content_type, b"m4a")
			|| contains_ascii_ignore_case(content_type, b"aac")
		{
			Some(Self::Mp4)
		} else {
			None
		}
	}

	pub fn from_bytes(data: &[u8]) -> Option<Self> {
		if data.starts_with(b"fLaC") {
			Some(Self::Flac)
		} else if data.len() >= 8 && &data[4..8] == b"ftyp" {
			Some(Self::Mp4)
		} else {
			None
		}
	}

	pub fn extension(self) -> &'static str {
		match self {
			Self::Flac => "flac",
			Self::Mp4 => "m4a",
		}
	}
}

#[derive(Debug, thiserror::Error)]
pub enum TagError {
	#[error("unsupported audio format")]
	UnsupportedFormat,
	#[error("io error: {0}")]
	Io(#[from] std::io::Error),
	#[error("mp4 metadata error: {0}")]
	Mp4(#[from] mp4ameta::Error),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReplayGain {
	pub track_gain: Option<f64>,
	pub track_peak: Option<f64>,
	pub album_gain: Option<f64>,
	pub album_peak: Option<f64>,
}

impl ReplayGain {
	pub fn is_empty(&self) -> bool {
		self.track_gain.is_none()
			&& self.track_peak.is_none()
			&& self.album_gain.is_none()
			&& self.album_peak.is_none()
	}
}

#[derive(Clone, Debug)]
pub struct TrackMetadata {
	pub vendor: Cow<'static, str>,
	pub title: Option<String>,
	pub artists: Vec<String>,
	pub album: Option<String>,
	pub album_artists: Vec<String>,
	pub track_number: Option<u32>,
	pub track_total: Option<u32>,
	pub disc_number: Option<u32>,
	pub disc_total: Option<u32>,
	pub date: Option<String>,
	pub isrc: Option<String>,
	pub copyright: Option<String>,
	pub barcode: Option<String>,
	pub release_type: Option<String>,
	pub url: Option<String>,
	pub bpm: Option<f64>,
	pub explicit: bool,
	pub replay_gain: ReplayGain,
	pub composers: Vec<String>,
	pub lyricists: Vec<String>,
	pub producers: Vec<String>,
	pub mixers: Vec<String>,
	pub engineers: Vec<String>,
	pub conductors: Vec<String>,
	pub performers: Vec<String>,
	pub label: Option<String>,
	pub lyrics: Option<String>,
	pub unsynced_lyrics: Option<String>,
	pub cover_art: Option<Bytes>,
	pub extra_tags: Vec<(Cow<'static, str>, String)>,
}

impl Default for TrackMetadata {
	fn default() -> Self {
		Self {
			vendor: Cow::Borrowed(DEFAULT_TAG_VENDOR),
			title: None,
			artists: Vec::new(),
			album: None,
			album_artists: Vec::new(),
			track_number: None,
			track_total: None,
			disc_number: None,
			disc_total: None,
			date: None,
			isrc: None,
			copyright: None,
			barcode: None,
			release_type: None,
			url: None,
			bpm: None,
			explicit: false,
			replay_gain: ReplayGain::default(),
			composers: Vec::new(),
			lyricists: Vec::new(),
			producers: Vec::new(),
			mixers: Vec::new(),
			engineers: Vec::new(),
			conductors: Vec::new(),
			performers: Vec::new(),
			label: None,
			lyrics: None,
			unsynced_lyrics: None,
			cover_art: None,
			extra_tags: Vec::new(),
		}
	}
}

impl TrackMetadata {
	pub fn from_track(track: &Track, info: &PlaybackInfo, cover_art: Option<Bytes>) -> Self {
		Self::from_track_and_album(track, &track.album, info, cover_art)
	}

	pub fn from_track_and_album(
		track: &Track,
		album: &Album,
		info: &PlaybackInfo,
		cover_art: Option<Bytes>,
	) -> Self {
		let title =
			non_empty(&track.title).map(|base| match non_empty_opt(track.version.as_deref()) {
				Some(version) if !base.contains(version) => format!("{base} ({version})"),
				_ => base.to_string(),
			});

		let mut artists = Vec::with_capacity(track.artists.len().max(1));
		for artist in &track.artists {
			if let Some(name) = non_empty(&artist.name) {
				artists.push(name.to_string());
			}
		}
		if artists.is_empty()
			&& let Some(name) = non_empty(&track.artist.name)
		{
			artists.push(name.to_string());
		}

		let album_title = non_empty(&album.title)
			.or_else(|| non_empty(&track.album.title))
			.map(str::to_string);

		let album_artist_slice = album.artists.as_deref().unwrap_or(&[]);
		let mut album_artists = Vec::with_capacity(album_artist_slice.len().max(1));
		for artist in album_artist_slice {
			if let Some(name) = non_empty(&artist.name) {
				album_artists.push(name.to_string());
			}
		}
		if album_artists.is_empty()
			&& let Some(name) = album
				.artist
				.as_ref()
				.and_then(|a| non_empty(&a.name))
				.or_else(|| track.album.artist.as_ref().and_then(|a| non_empty(&a.name)))
				.or_else(|| non_empty(&track.artist.name))
		{
			album_artists.push(name.to_string());
		}

		let track_number = u32::try_from(track.track_number).ok().filter(|n| *n > 0);
		let track_total = album
			.number_of_tracks
			.or(track.album.number_of_tracks)
			.and_then(|n| u32::try_from(n).ok())
			.filter(|n| *n > 0);

		let raw_disc = track.disc_number.unwrap_or(track.volume_number);
		let disc_number = u32::try_from(raw_disc).ok().filter(|n| *n > 0);
		let disc_total = album
			.number_of_volumes
			.or(track.album.number_of_volumes)
			.and_then(|n| u32::try_from(n).ok())
			.filter(|n| *n > 0);

		let date = non_empty_opt(track.release_date.as_deref())
			.or_else(|| non_empty_opt(album.release_date.as_deref()))
			.or_else(|| non_empty_opt(track.album.release_date.as_deref()))
			.or_else(|| non_empty_opt(track.stream_start_date.as_deref()))
			.map(|d| d.get(..10).unwrap_or(d).to_string());

		let isrc = non_empty_opt(track.isrc.as_deref()).map(str::to_string);
		let copyright = non_empty_opt(track.copyright.as_deref())
			.or_else(|| non_empty_opt(album.copyright.as_deref()))
			.or_else(|| non_empty_opt(track.album.copyright.as_deref()))
			.map(str::to_string);
		let barcode = non_empty_opt(album.upc.as_deref())
			.or_else(|| non_empty_opt(track.album.upc.as_deref()))
			.map(str::to_string);
		let release_type = non_empty_opt(album.album_type.as_deref())
			.or_else(|| non_empty_opt(track.album.album_type.as_deref()))
			.map(str::to_string);
		let url = non_empty(&track.url).map(str::to_string);
		let bpm = track.bpm.filter(|b| b.is_finite() && *b > 0.0);

		let replay_gain = ReplayGain {
			track_gain: info.track_replay_gain.or(track.replay_gain),
			track_peak: info.track_peak_amplitude.or(track.peak),
			album_gain: info.album_replay_gain,
			album_peak: info.album_peak_amplitude,
		};

		Self {
			vendor: Cow::Borrowed(DEFAULT_TAG_VENDOR),
			title,
			artists,
			album: album_title,
			album_artists,
			track_number,
			track_total,
			disc_number,
			disc_total,
			date,
			isrc,
			copyright,
			barcode,
			release_type,
			url,
			bpm,
			explicit: track.explicit,
			replay_gain,
			composers: Vec::new(),
			lyricists: Vec::new(),
			producers: Vec::new(),
			mixers: Vec::new(),
			engineers: Vec::new(),
			conductors: Vec::new(),
			performers: Vec::new(),
			label: None,
			lyrics: None,
			unsynced_lyrics: None,
			cover_art,
			extra_tags: Vec::new(),
		}
	}

	pub fn with_vendor(mut self, vendor: impl Into<Cow<'static, str>>) -> Self {
		self.vendor = vendor.into();
		self
	}

	pub fn with_tag(mut self, key: impl Into<Cow<'static, str>>, value: impl Into<String>) -> Self {
		let value = value.into();
		if !value.is_empty() {
			self.extra_tags.push((key.into(), value));
		}
		self
	}

	pub fn with_cover_art(mut self, cover_art: Bytes) -> Self {
		self.cover_art = Some(cover_art);
		self
	}

	pub fn with_lyrics(mut self, lyrics: &Lyrics) -> Self {
		if !lyrics.subtitles.is_empty() {
			self.lyrics = Some(lyrics.subtitles.clone());
			if !lyrics.lyrics.is_empty() && lyrics.lyrics != lyrics.subtitles {
				self.unsynced_lyrics = Some(lyrics.lyrics.clone());
			}
		} else if !lyrics.lyrics.is_empty() {
			self.lyrics = Some(lyrics.lyrics.clone());
		}
		self
	}

	pub fn with_lyrics_owned(mut self, lyrics: Lyrics) -> Self {
		if !lyrics.subtitles.is_empty() {
			if !lyrics.lyrics.is_empty() && lyrics.lyrics != lyrics.subtitles {
				self.unsynced_lyrics = Some(lyrics.lyrics);
			}
			self.lyrics = Some(lyrics.subtitles);
		} else if !lyrics.lyrics.is_empty() {
			self.lyrics = Some(lyrics.lyrics);
		}
		self
	}

	pub fn with_contributors(mut self, contributors: &[TrackContributor]) -> Self {
		for contributor in contributors {
			let name = contributor.name.trim();
			let role = contributor.role.trim();
			if name.is_empty() || role.is_empty() {
				continue;
			}
			let mut matched = false;
			if contains_ascii_ignore_case(role, b"composer")
				|| role.eq_ignore_ascii_case("music")
				|| role.eq_ignore_ascii_case("songwriter")
				|| role.eq_ignore_ascii_case("writer")
			{
				push_unique(&mut self.composers, name);
				matched = true;
			}
			if contains_ascii_ignore_case(role, b"lyricist")
				|| role.eq_ignore_ascii_case("lyrics")
				|| role.eq_ignore_ascii_case("author")
			{
				push_unique(&mut self.lyricists, name);
				matched = true;
			}
			if contains_ascii_ignore_case(role, b"producer") {
				push_unique(&mut self.producers, name);
				matched = true;
			}
			let has_mix = contains_ascii_ignore_case(role, b"mix");
			if has_mix {
				push_unique(&mut self.mixers, name);
				matched = true;
			}
			if contains_ascii_ignore_case(role, b"engineer") && !has_mix {
				push_unique(&mut self.engineers, name);
				matched = true;
			}
			if contains_ascii_ignore_case(role, b"conductor") {
				push_unique(&mut self.conductors, name);
				matched = true;
			}
			if role.eq_ignore_ascii_case("record label") || role.eq_ignore_ascii_case("label") {
				if self.label.is_none() {
					self.label = Some(name.to_string());
				}
				matched = true;
			}
			if !matched {
				push_unique_performer(&mut self.performers, name, role);
			}
		}
		self
	}

	pub fn is_empty(&self) -> bool {
		self.title.is_none()
			&& self.artists.is_empty()
			&& self.album.is_none()
			&& self.album_artists.is_empty()
			&& self.track_number.is_none()
			&& self.track_total.is_none()
			&& self.disc_number.is_none()
			&& self.disc_total.is_none()
			&& self.date.is_none()
			&& self.isrc.is_none()
			&& self.copyright.is_none()
			&& self.barcode.is_none()
			&& self.release_type.is_none()
			&& self.url.is_none()
			&& self.bpm.is_none()
			&& !self.explicit
			&& self.replay_gain.is_empty()
			&& self.composers.is_empty()
			&& self.lyricists.is_empty()
			&& self.producers.is_empty()
			&& self.mixers.is_empty()
			&& self.engineers.is_empty()
			&& self.conductors.is_empty()
			&& self.performers.is_empty()
			&& self.label.is_none()
			&& self.lyrics.is_none()
			&& self.unsynced_lyrics.is_none()
			&& self.cover_art.is_none()
			&& self.extra_tags.is_empty()
	}
}

pub fn tag_bytes(
	format: AudioFormat,
	data: Bytes,
	metadata: &TrackMetadata,
) -> Result<Bytes, TagError> {
	match format {
		AudioFormat::Flac => Ok(flac::tag_bytes(data, metadata)),
		AudioFormat::Mp4 => mp4::tag_bytes(data, metadata),
	}
}

pub fn tag_bytes_auto(data: Bytes, metadata: &TrackMetadata) -> Result<Bytes, TagError> {
	let format = AudioFormat::from_bytes(&data).ok_or(TagError::UnsupportedFormat)?;
	tag_bytes(format, data, metadata)
}

pub fn tag_file(
	format: AudioFormat,
	path: &Path,
	metadata: &TrackMetadata,
) -> Result<(), TagError> {
	match format {
		AudioFormat::Flac => flac::tag_file(path, metadata),
		AudioFormat::Mp4 => mp4::tag_file(path, metadata),
	}
}

fn non_empty(value: &str) -> Option<&str> {
	(!value.is_empty()).then_some(value)
}

fn non_empty_opt(value: Option<&str>) -> Option<&str> {
	value.filter(|v| !v.is_empty())
}

fn contains_ascii_ignore_case(haystack: &str, needle_lower_ascii: &[u8]) -> bool {
	if needle_lower_ascii.is_empty() {
		return true;
	}
	haystack
		.as_bytes()
		.windows(needle_lower_ascii.len())
		.any(|w| w.eq_ignore_ascii_case(needle_lower_ascii))
}

fn push_unique(list: &mut Vec<String>, value: &str) {
	if !list.iter().any(|existing| existing == value) {
		list.push(value.to_string());
	}
}

fn push_unique_performer(list: &mut Vec<String>, name: &str, role: &str) {
	let target_len = name.len() + role.len() + 3;
	let exists = list.iter().any(|existing| {
		existing.len() == target_len
			&& existing.starts_with(name)
			&& existing.as_bytes().get(name.len()..name.len() + 2) == Some(b" (")
			&& existing.as_bytes().last() == Some(&b')')
			&& &existing[name.len() + 2..existing.len() - 1] == role
	});
	if !exists {
		let mut entry = String::with_capacity(target_len);
		entry.push_str(name);
		entry.push_str(" (");
		entry.push_str(role);
		entry.push(')');
		list.push(entry);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn catalog_gain_is_a_track_fallback_only() {
		let track = Track {
			replay_gain: Some(-7.5),
			peak: Some(0.92),
			..Default::default()
		};
		let gain = TrackMetadata::from_track(&track, &PlaybackInfo::default(), None).replay_gain;
		assert_eq!(gain.track_gain, Some(-7.5));
		assert_eq!(gain.track_peak, Some(0.92));
		assert_eq!(gain.album_gain, None);
		assert_eq!(gain.album_peak, None);
		let info = PlaybackInfo {
			track_replay_gain: Some(-7.8),
			album_replay_gain: Some(-5.2),
			..Default::default()
		};
		let gain = TrackMetadata::from_track(&track, &info, None).replay_gain;
		assert_eq!(gain.track_gain, Some(-7.8));
		assert_eq!(gain.album_gain, Some(-5.2));
	}
}
