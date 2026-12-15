use std::borrow::Cow;

use bytes::Bytes;

use crate::models::{Lyrics, PlaybackInfo, Track};

pub const DEFAULT_VORBIS_VENDOR: &str = "tss-tidal";

#[derive(Clone, Debug)]
pub struct FlacMetadata {
	pub vendor: Cow<'static, str>,
	pub tags: Vec<(Cow<'static, str>, String)>,
	pub cover_art: Option<Bytes>,
}

impl Default for FlacMetadata {
	fn default() -> Self {
		Self {
			vendor: Cow::Borrowed(DEFAULT_VORBIS_VENDOR),
			tags: Vec::new(),
			cover_art: None,
		}
	}
}

impl FlacMetadata {
	pub fn from_track(track: &Track, info: &PlaybackInfo, cover_art: Option<Bytes>) -> Self {
		let mut tags: Vec<(Cow<'static, str>, String)> = Vec::new();
		if !track.title.is_empty() {
			tags.push((Cow::Borrowed("TITLE"), track.title.clone()));
		}

		let artists: Vec<&str> = track
			.artists
			.iter()
			.map(|a| a.name.as_str())
			.filter(|n| !n.is_empty())
			.collect();
		if !artists.is_empty() {
			tags.push((Cow::Borrowed("ARTIST"), artists.join(", ")));
		} else if !track.artist.name.is_empty() {
			tags.push((Cow::Borrowed("ARTIST"), track.artist.name.clone()));
		}

		if !track.album.title.is_empty() {
			tags.push((Cow::Borrowed("ALBUM"), track.album.title.clone()));
		}

		let album_artist = track
			.album
			.artist
			.as_ref()
			.map(|a| a.name.as_str())
			.filter(|n| !n.is_empty())
			.or_else(|| (!track.artist.name.is_empty()).then_some(track.artist.name.as_str()));
		if let Some(album_artist) = album_artist {
			tags.push((Cow::Borrowed("ALBUMARTIST"), album_artist.to_string()));
		}

		if track.track_number > 0 {
			tags.push((Cow::Borrowed("TRACKNUMBER"), track.track_number.to_string()));
		}
		if let Some(total) = track.album.number_of_tracks
			&& total > 0
		{
			tags.push((Cow::Borrowed("TRACKTOTAL"), total.to_string()));
		}

		let disc_number = track.disc_number.unwrap_or(track.volume_number);
		if disc_number > 0 {
			tags.push((Cow::Borrowed("DISCNUMBER"), disc_number.to_string()));
		}
		if let Some(total) = track.album.number_of_volumes
			&& total > 0
		{
			tags.push((Cow::Borrowed("DISCTOTAL"), total.to_string()));
		}

		let date = track
			.release_date
			.as_deref()
			.or(track.album.release_date.as_deref())
			.or(track.stream_start_date.as_deref())
			.filter(|d| !d.is_empty());
		if let Some(date) = date {
			let formatted = date.get(..10).unwrap_or(date);
			tags.push((Cow::Borrowed("DATE"), formatted.to_string()));
		}

		if let Some(isrc) = track.isrc.as_deref().filter(|v| !v.is_empty()) {
			tags.push((Cow::Borrowed("ISRC"), isrc.to_string()));
		}
		if let Some(copyright) = track
			.copyright
			.as_deref()
			.or(track.album.copyright.as_deref())
			.filter(|v| !v.is_empty())
		{
			tags.push((Cow::Borrowed("COPYRIGHT"), copyright.to_string()));
		}
		if let Some(upc) = track.album.upc.as_deref().filter(|v| !v.is_empty()) {
			tags.push((Cow::Borrowed("BARCODE"), upc.to_string()));
		}
		if let Some(bpm) = track.bpm.filter(|b| b.is_finite() && *b > 0.0) {
			tags.push((Cow::Borrowed("BPM"), bpm.to_string()));
		}
		if track.explicit {
			tags.push((Cow::Borrowed("EXPLICIT"), "1".to_string()));
		}

		let gains = [
			("REPLAYGAIN_TRACK_GAIN", info.track_replay_gain, true),
			(
				"REPLAYGAIN_TRACK_PEAK",
				info.track_peak_amplitude.or(track.peak),
				false,
			),
			(
				"REPLAYGAIN_ALBUM_GAIN",
				info.album_replay_gain.or(track.replay_gain),
				true,
			),
			("REPLAYGAIN_ALBUM_PEAK", info.album_peak_amplitude, false),
		];
		for (key, value, is_gain) in gains {
			if let Some(value) = value {
				tags.push((
					Cow::Borrowed(key),
					if is_gain {
						format!("{value:.2} dB")
					} else {
						format!("{value:.6}")
					},
				));
			}
		}

		Self {
			vendor: Cow::Borrowed(DEFAULT_VORBIS_VENDOR),
			tags,
			cover_art,
		}
	}

	pub fn with_vendor(mut self, vendor: impl Into<Cow<'static, str>>) -> Self {
		self.vendor = vendor.into();
		self
	}

	pub fn with_tag(mut self, key: impl Into<Cow<'static, str>>, value: impl Into<String>) -> Self {
		let value = value.into();
		if !value.is_empty() {
			self.tags.push((key.into(), value));
		}
		self
	}

	pub fn with_cover_art(mut self, cover_art: Bytes) -> Self {
		self.cover_art = Some(cover_art);
		self
	}

	pub fn with_lyrics(mut self, lyrics: &Lyrics) -> Self {
		if !lyrics.subtitles.is_empty() {
			self.tags
				.push((Cow::Borrowed("LYRICS"), lyrics.subtitles.clone()));
			if !lyrics.lyrics.is_empty() && lyrics.lyrics != lyrics.subtitles {
				self.tags
					.push((Cow::Borrowed("UNSYNCEDLYRICS"), lyrics.lyrics.clone()));
			}
		} else if !lyrics.lyrics.is_empty() {
			self.tags
				.push((Cow::Borrowed("LYRICS"), lyrics.lyrics.clone()));
		}
		self
	}
}

fn build_vorbis_comment_payload(
	vendor: &str,
	tags: &[(Cow<'static, str>, String)],
) -> Option<Vec<u8>> {
	let vendor_bytes = vendor.as_bytes();
	let mut payload = Vec::new();
	payload.extend_from_slice(&(vendor_bytes.len() as u32).to_le_bytes());
	payload.extend_from_slice(vendor_bytes);
	payload.extend_from_slice(&(tags.len() as u32).to_le_bytes());

	for (key, value) in tags {
		let entry = format!("{key}={value}");
		let bytes = entry.as_bytes();
		payload.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
		payload.extend_from_slice(bytes);
	}

	(payload.len() <= 0x00ff_ffff).then_some(payload)
}

fn build_picture_payload(image: &[u8]) -> Option<Vec<u8>> {
	let mime: &[u8] = if image.starts_with(b"\x89PNG\r\n\x1a\n") {
		b"image/png"
	} else if image.starts_with(b"\xff\xd8\xff") {
		b"image/jpeg"
	} else {
		return None;
	};

	let total_len = 4 + 4 + mime.len() + 4 + 4 * 4 + 4 + image.len();
	if total_len > 0x00ff_ffff {
		return None;
	}

	let mut payload = Vec::with_capacity(total_len);
	payload.extend_from_slice(&3u32.to_be_bytes());
	payload.extend_from_slice(&(mime.len() as u32).to_be_bytes());
	payload.extend_from_slice(mime);
	payload.extend_from_slice(&0u32.to_be_bytes());
	payload.extend_from_slice(&0u32.to_be_bytes());
	payload.extend_from_slice(&0u32.to_be_bytes());
	payload.extend_from_slice(&0u32.to_be_bytes());
	payload.extend_from_slice(&0u32.to_be_bytes());
	payload.extend_from_slice(&(image.len() as u32).to_be_bytes());
	payload.extend_from_slice(image);

	Some(payload)
}

pub fn embed_flac_metadata(first_chunk: Bytes, metadata: &FlacMetadata) -> (Bytes, i64) {
	if !first_chunk.starts_with(b"fLaC") {
		return (first_chunk, 0);
	}

	let vorbis_payload = (!metadata.tags.is_empty())
		.then(|| build_vorbis_comment_payload(&metadata.vendor, &metadata.tags))
		.flatten();
	let picture_payload = metadata
		.cover_art
		.as_deref()
		.and_then(build_picture_payload);
	if vorbis_payload.is_none() && picture_payload.is_none() {
		return (first_chunk, 0);
	}

	let mut existing_blocks: Vec<(u8, &[u8])> = Vec::new();
	let mut pos = 4usize;
	let mut found_last = false;

	while pos + 4 <= first_chunk.len() {
		let hdr = first_chunk[pos];
		let is_last = (hdr & 0x80) != 0;
		let block_type = hdr & 0x7f;
		let len = ((first_chunk[pos + 1] as usize) << 16)
			| ((first_chunk[pos + 2] as usize) << 8)
			| (first_chunk[pos + 3] as usize);
		pos += 4;

		if pos + len > first_chunk.len() {
			return (first_chunk, 0);
		}

		let replace_vorbis = block_type == 4 && vorbis_payload.is_some();
		let replace_picture = block_type == 6 && picture_payload.is_some();
		if !replace_vorbis && !replace_picture {
			existing_blocks.push((block_type, &first_chunk[pos..pos + len]));
		}
		pos += len;

		if is_last {
			found_last = true;
			break;
		}
	}

	if !found_last || existing_blocks.is_empty() {
		return (first_chunk, 0);
	}

	let mut extra_blocks: Vec<(u8, Vec<u8>)> = Vec::new();
	if let Some(payload) = vorbis_payload {
		extra_blocks.push((4, payload));
	}
	if let Some(payload) = picture_payload {
		extra_blocks.push((6, payload));
	}

	let total_blocks = existing_blocks.len() + extra_blocks.len();
	let extra_bytes: usize = extra_blocks.iter().map(|(_, b)| 4 + b.len()).sum();
	let mut out = Vec::with_capacity(first_chunk.len() + extra_bytes);
	out.extend_from_slice(b"fLaC");

	let mut block_index = 0usize;
	for (block_type, payload) in existing_blocks {
		block_index += 1;
		let is_last = block_index == total_blocks;
		let len = payload.len();
		out.push(block_type | if is_last { 0x80 } else { 0 });
		out.push(((len >> 16) & 0xff) as u8);
		out.push(((len >> 8) & 0xff) as u8);
		out.push((len & 0xff) as u8);
		out.extend_from_slice(payload);
	}

	for (block_type, payload) in extra_blocks {
		block_index += 1;
		let is_last = block_index == total_blocks;
		let len = payload.len();
		out.push(block_type | if is_last { 0x80 } else { 0 });
		out.push(((len >> 16) & 0xff) as u8);
		out.push(((len >> 8) & 0xff) as u8);
		out.push((len & 0xff) as u8);
		out.extend_from_slice(&payload);
	}

	let new_header_len = out.len();
	out.extend_from_slice(&first_chunk[pos..]);
	let delta = new_header_len as i64 - pos as i64;

	(Bytes::from(out), delta)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::models::{Album, Artist};

	#[test]
	fn test_embed_flac_metadata_preserves_audio_and_injects_blocks() {
		let mut raw = Vec::new();
		raw.extend_from_slice(b"fLaC");
		raw.extend_from_slice(&[0x00, 0x00, 0x00, 34]);
		raw.extend_from_slice(&[0x11; 34]);
		raw.extend_from_slice(&[0x83, 0x00, 0x00, 18]);
		raw.extend_from_slice(&[0x22; 18]);
		let audio_frames = b"\xff\xf8audio_payload_bytes";
		raw.extend_from_slice(audio_frames);

		let track = Track {
			id: 1,
			title: "Test Song".to_string(),
			track_number: 3,
			volume_number: 1,
			artist: Artist {
				id: 10,
				name: "Main Artist".to_string(),
				..Default::default()
			},
			album: Album {
				id: 20,
				title: "Test Album".to_string(),
				number_of_tracks: Some(12),
				release_date: Some("2024-05-01".to_string()),
				..Default::default()
			},
			..Default::default()
		};
		let info = PlaybackInfo {
			track_replay_gain: Some(-8.6),
			track_peak_amplitude: Some(0.98),
			album_replay_gain: Some(-7.25),
			album_peak_amplitude: Some(1.0),
			..Default::default()
		};
		let meta = FlacMetadata::from_track(
			&track,
			&info,
			Some(Bytes::from_static(b"\xff\xd8\xff\xe0jpeg")),
		);

		let (tagged, delta) = embed_flac_metadata(Bytes::from(raw.clone()), &meta);
		assert_eq!(tagged.len() as i64 - raw.len() as i64, delta);
		assert!(tagged.starts_with(b"fLaC"));
		assert!(
			tagged
				.windows(DEFAULT_VORBIS_VENDOR.len())
				.any(|w| w == DEFAULT_VORBIS_VENDOR.as_bytes())
		);
		for needle in [
			&b"REPLAYGAIN_TRACK_GAIN=-8.60 dB"[..],
			b"REPLAYGAIN_TRACK_PEAK=0.980000",
			b"REPLAYGAIN_ALBUM_GAIN=-7.25 dB",
			b"REPLAYGAIN_ALBUM_PEAK=1.000000",
		] {
			assert!(tagged.windows(needle.len()).any(|w| w == needle));
		}
		assert!(tagged.ends_with(audio_frames));

		let mut pos = 4usize;
		let mut types = Vec::new();
		loop {
			let hdr = tagged[pos];
			let is_last = (hdr & 0x80) != 0;
			let block_type = hdr & 0x7f;
			let len = ((tagged[pos + 1] as usize) << 16)
				| ((tagged[pos + 2] as usize) << 8)
				| (tagged[pos + 3] as usize);
			pos += 4 + len;
			types.push((block_type, is_last));
			if is_last {
				break;
			}
		}
		assert_eq!(types, vec![(0, false), (3, false), (4, false), (6, true)]);
		assert_eq!(&tagged[pos..], audio_frames);

		let non_flac = Bytes::from_static(b"not a flac file");
		let (untouched, zero_delta) = embed_flac_metadata(non_flac.clone(), &meta);
		assert_eq!(untouched, non_flac);
		assert_eq!(zero_delta, 0);
	}

	#[test]
	fn test_flac_metadata_downloader_tags_vendor_and_lyrics() {
		let track = Track {
			id: 2,
			title: "Downloader Track".to_string(),
			explicit: true,
			isrc: Some("USRC12345678".to_string()),
			copyright: Some("(P) Track Copyright".to_string()),
			bpm: Some(128.0),
			album: Album {
				id: 3,
				title: "Downloader Album".to_string(),
				copyright: Some("(C) Album Copyright".to_string()),
				upc: Some("0123456789012".to_string()),
				..Default::default()
			},
			..Default::default()
		};
		let synced_lyrics = Lyrics {
			track_id: 2,
			lyrics: "Plain line".to_string(),
			subtitles: "[00:01.00] Synced line".to_string(),
			..Default::default()
		};

		let meta = FlacMetadata::from_track(&track, &PlaybackInfo::default(), None)
			.with_vendor("custom-dl")
			.with_tag("CUSTOM_TAG".to_string(), "value")
			.with_tag("EMPTY_TAG", "")
			.with_lyrics(&synced_lyrics);

		assert_eq!(meta.vendor, "custom-dl");
		assert!(
			meta.tags
				.contains(&(Cow::Borrowed("ISRC"), "USRC12345678".to_string()))
		);
		assert!(meta.tags.contains(&(
			Cow::Borrowed("COPYRIGHT"),
			"(P) Track Copyright".to_string()
		)));
		assert!(
			meta.tags
				.contains(&(Cow::Borrowed("BARCODE"), "0123456789012".to_string()))
		);
		assert!(
			meta.tags
				.contains(&(Cow::Borrowed("BPM"), "128".to_string()))
		);
		assert!(
			meta.tags
				.contains(&(Cow::Borrowed("EXPLICIT"), "1".to_string()))
		);
		assert!(
			meta.tags
				.contains(&(Cow::Borrowed("CUSTOM_TAG"), "value".to_string()))
		);
		assert!(!meta.tags.iter().any(|(k, _)| k == "EMPTY_TAG"));
		assert!(meta.tags.contains(&(
			Cow::Borrowed("LYRICS"),
			"[00:01.00] Synced line".to_string()
		)));
		assert!(
			meta.tags
				.contains(&(Cow::Borrowed("UNSYNCEDLYRICS"), "Plain line".to_string()))
		);

		let mut raw = Vec::new();
		raw.extend_from_slice(b"fLaC");
		raw.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
		raw.extend_from_slice(&[0x11; 34]);
		let (tagged, _) = embed_flac_metadata(Bytes::from(raw), &meta);
		assert!(tagged.windows(9).any(|w| w == b"custom-dl"));
		assert!(tagged.windows(16).any(|w| w == b"CUSTOM_TAG=value"));

		let plain_only = Lyrics {
			track_id: 2,
			lyrics: "Only plain".to_string(),
			subtitles: String::new(),
			..Default::default()
		};
		let plain_meta = FlacMetadata::default().with_lyrics(&plain_only);
		assert_eq!(
			plain_meta.tags,
			vec![(Cow::Borrowed("LYRICS"), "Only plain".to_string())]
		);
	}

	#[test]
	fn test_build_picture_payload_rejects_non_image() {
		assert!(build_picture_payload(b"<html>not an image</html>").is_none());
	}
}
