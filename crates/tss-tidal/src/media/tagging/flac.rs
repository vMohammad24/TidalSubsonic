use std::borrow::Cow;
use std::io::Write;
use std::path::Path;

use bytes::Bytes;

use super::{TagError, TrackMetadata};

pub fn tag_bytes(data: Bytes, metadata: &TrackMetadata) -> Bytes {
	embed_flac_metadata(data, metadata).0
}

pub fn tag_file(path: &Path, metadata: &TrackMetadata) -> Result<(), TagError> {
	let raw = std::fs::read(path)?;
	let original_len = raw.len();
	let (head, tail, delta) = split_flac_metadata(Bytes::from(raw), metadata);
	let new_len = head.len() + tail.as_ref().map_or(0, Bytes::len);
	if delta != 0 || new_len != original_len {
		let mut file = std::fs::File::create(path)?;
		file.write_all(&head)?;
		if let Some(tail) = tail {
			file.write_all(&tail)?;
		}
	}
	Ok(())
}

fn collect_vorbis_tags(metadata: &TrackMetadata) -> Vec<(Cow<'static, str>, String)> {
	let mut tags: Vec<(Cow<'static, str>, String)> = Vec::new();

	if let Some(title) = metadata.title.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("TITLE"), title.to_string()));
	}
	for artist in &metadata.artists {
		if !artist.is_empty() {
			tags.push((Cow::Borrowed("ARTIST"), artist.clone()));
		}
	}
	if let Some(album) = metadata.album.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("ALBUM"), album.to_string()));
	}
	for album_artist in &metadata.album_artists {
		if !album_artist.is_empty() {
			tags.push((Cow::Borrowed("ALBUMARTIST"), album_artist.clone()));
		}
	}
	if let Some(track_number) = metadata.track_number.filter(|n| *n > 0) {
		tags.push((Cow::Borrowed("TRACKNUMBER"), track_number.to_string()));
	}
	if let Some(track_total) = metadata.track_total.filter(|n| *n > 0) {
		tags.push((Cow::Borrowed("TRACKTOTAL"), track_total.to_string()));
	}
	if let Some(disc_number) = metadata.disc_number.filter(|n| *n > 0) {
		tags.push((Cow::Borrowed("DISCNUMBER"), disc_number.to_string()));
	}
	if let Some(disc_total) = metadata.disc_total.filter(|n| *n > 0) {
		tags.push((Cow::Borrowed("DISCTOTAL"), disc_total.to_string()));
	}
	if let Some(date) = metadata.date.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("DATE"), date.to_string()));
	}
	if let Some(isrc) = metadata.isrc.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("ISRC"), isrc.to_string()));
	}
	if let Some(copyright) = metadata.copyright.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("COPYRIGHT"), copyright.to_string()));
	}
	if let Some(barcode) = metadata.barcode.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("BARCODE"), barcode.to_string()));
	}
	if let Some(release_type) = metadata.release_type.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("RELEASETYPE"), release_type.to_string()));
	}
	if let Some(url) = metadata.url.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("URL"), url.to_string()));
	}
	if let Some(bpm) = metadata.bpm.filter(|b| b.is_finite() && *b > 0.0) {
		tags.push((Cow::Borrowed("BPM"), bpm.to_string()));
	}
	if metadata.explicit {
		tags.push((Cow::Borrowed("EXPLICIT"), "1".to_string()));
	}

	let gains = [
		(
			"REPLAYGAIN_TRACK_GAIN",
			metadata.replay_gain.track_gain,
			true,
		),
		(
			"REPLAYGAIN_TRACK_PEAK",
			metadata.replay_gain.track_peak,
			false,
		),
		(
			"REPLAYGAIN_ALBUM_GAIN",
			metadata.replay_gain.album_gain,
			true,
		),
		(
			"REPLAYGAIN_ALBUM_PEAK",
			metadata.replay_gain.album_peak,
			false,
		),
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

	if let Some(lyrics) = metadata.lyrics.as_deref().filter(|v| !v.is_empty()) {
		tags.push((Cow::Borrowed("LYRICS"), lyrics.to_string()));
	}
	if let Some(unsynced) = metadata
		.unsynced_lyrics
		.as_deref()
		.filter(|v| !v.is_empty())
	{
		tags.push((Cow::Borrowed("UNSYNCEDLYRICS"), unsynced.to_string()));
	}

	for (key, value) in &metadata.extra_tags {
		if !value.is_empty() {
			tags.push((key.clone(), value.clone()));
		}
	}

	tags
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

pub fn split_flac_metadata(
	first_chunk: Bytes,
	metadata: &TrackMetadata,
) -> (Bytes, Option<Bytes>, i64) {
	if !first_chunk.starts_with(b"fLaC") {
		return (first_chunk, None, 0);
	}

	let vorbis_tags = collect_vorbis_tags(metadata);
	let vorbis_payload = (!vorbis_tags.is_empty())
		.then(|| build_vorbis_comment_payload(&metadata.vendor, &vorbis_tags))
		.flatten();
	let picture_payload = metadata
		.cover_art
		.as_deref()
		.and_then(build_picture_payload);
	if vorbis_payload.is_none() && picture_payload.is_none() {
		return (first_chunk, None, 0);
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
			return (first_chunk, None, 0);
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
		return (first_chunk, None, 0);
	}

	let mut extra_blocks: Vec<(u8, Vec<u8>)> = Vec::new();
	if let Some(payload) = vorbis_payload {
		extra_blocks.push((4, payload));
	}
	if let Some(payload) = picture_payload {
		extra_blocks.push((6, payload));
	}

	let total_blocks = existing_blocks.len() + extra_blocks.len();
	let existing_bytes: usize = existing_blocks.iter().map(|(_, b)| 4 + b.len()).sum();
	let extra_bytes: usize = extra_blocks.iter().map(|(_, b)| 4 + b.len()).sum();
	let mut out = Vec::with_capacity(4 + existing_bytes + extra_bytes);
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

	let delta = out.len() as i64 - pos as i64;
	let tail = (pos < first_chunk.len()).then(|| first_chunk.slice(pos..));

	(Bytes::from(out), tail, delta)
}

pub fn embed_flac_metadata(first_chunk: Bytes, metadata: &TrackMetadata) -> (Bytes, i64) {
	let (head, tail, delta) = split_flac_metadata(first_chunk, metadata);
	match tail {
		Some(tail) => {
			let mut out = Vec::with_capacity(head.len() + tail.len());
			out.extend_from_slice(&head);
			out.extend_from_slice(&tail);
			(Bytes::from(out), delta)
		}
		None => (head, delta),
	}
}

#[cfg(test)]
mod tests {
	use super::super::DEFAULT_TAG_VENDOR;
	use super::*;
	use crate::models::{Album, Artist, Lyrics, PlaybackInfo, Track};

	fn sample_flac_bytes() -> Vec<u8> {
		let mut raw = Vec::new();
		raw.extend_from_slice(b"fLaC");
		raw.extend_from_slice(&[0x00, 0x00, 0x00, 34]);
		raw.extend_from_slice(&[0x11; 34]);
		raw.extend_from_slice(&[0x83, 0x00, 0x00, 18]);
		raw.extend_from_slice(&[0x22; 18]);
		raw.extend_from_slice(b"\xff\xf8audio_payload_bytes");
		raw
	}

	#[test]
	fn test_embed_flac_metadata_preserves_audio_and_injects_blocks() {
		let raw = sample_flac_bytes();
		let audio_frames = b"\xff\xf8audio_payload_bytes";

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
		let meta = TrackMetadata::from_track(
			&track,
			&info,
			Some(Bytes::from_static(b"\xff\xd8\xff\xe0jpeg")),
		);

		let (tagged, delta) = embed_flac_metadata(Bytes::from(raw.clone()), &meta);
		assert_eq!(tagged.len() as i64 - raw.len() as i64, delta);
		assert!(tagged.starts_with(b"fLaC"));
		assert!(
			tagged
				.windows(DEFAULT_TAG_VENDOR.len())
				.any(|w| w == DEFAULT_TAG_VENDOR.as_bytes())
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
	fn test_flac_metadata_downloader_tags_vendor_album_and_lyrics() {
		let track = Track {
			id: 2,
			title: "Downloader Track".to_string(),
			version: Some("2024 Remaster".to_string()),
			explicit: true,
			isrc: Some("USRC12345678".to_string()),
			copyright: Some("(P) Track Copyright".to_string()),
			bpm: Some(128.0),
			url: "https://tidal.com/track/2".to_string(),
			artists: vec![
				Artist {
					id: 1,
					name: "Artist One".to_string(),
					..Default::default()
				},
				Artist {
					id: 2,
					name: "Artist Two".to_string(),
					..Default::default()
				},
			],
			..Default::default()
		};
		let album = Album {
			id: 3,
			title: "Downloader Album".to_string(),
			number_of_tracks: Some(10),
			number_of_volumes: Some(2),
			copyright: Some("(C) Album Copyright".to_string()),
			upc: Some("0123456789012".to_string()),
			album_type: Some("ALBUM".to_string()),
			artists: Some(vec![Artist {
				id: 1,
				name: "Album Artist".to_string(),
				..Default::default()
			}]),
			..Default::default()
		};
		let synced_lyrics = Lyrics {
			track_id: 2,
			lyrics: "Plain line".to_string(),
			subtitles: "[00:01.00] Synced line".to_string(),
			..Default::default()
		};

		let meta =
			TrackMetadata::from_track_and_album(&track, &album, &PlaybackInfo::default(), None)
				.with_vendor("custom-dl")
				.with_tag("CUSTOM_TAG".to_string(), "value")
				.with_tag("EMPTY_TAG", "")
				.with_lyrics(&synced_lyrics);

		let tags = collect_vorbis_tags(&meta);
		assert_eq!(meta.vendor, "custom-dl");
		assert!(tags.contains(&(
			Cow::Borrowed("TITLE"),
			"Downloader Track (2024 Remaster)".to_string()
		)));
		assert!(tags.contains(&(Cow::Borrowed("ARTIST"), "Artist One".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("ARTIST"), "Artist Two".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("ALBUMARTIST"), "Album Artist".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("TRACKTOTAL"), "10".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("DISCTOTAL"), "2".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("ISRC"), "USRC12345678".to_string())));
		assert!(tags.contains(&(
			Cow::Borrowed("COPYRIGHT"),
			"(P) Track Copyright".to_string()
		)));
		assert!(tags.contains(&(Cow::Borrowed("BARCODE"), "0123456789012".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("RELEASETYPE"), "ALBUM".to_string())));
		assert!(tags.contains(&(
			Cow::Borrowed("URL"),
			"https://tidal.com/track/2".to_string()
		)));
		assert!(tags.contains(&(Cow::Borrowed("BPM"), "128".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("EXPLICIT"), "1".to_string())));
		assert!(tags.contains(&(Cow::Borrowed("CUSTOM_TAG"), "value".to_string())));
		assert!(!tags.iter().any(|(k, _)| k == "EMPTY_TAG"));
		assert!(tags.contains(&(
			Cow::Borrowed("LYRICS"),
			"[00:01.00] Synced line".to_string()
		)));
		assert!(tags.contains(&(Cow::Borrowed("UNSYNCEDLYRICS"), "Plain line".to_string())));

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
		let plain_meta = TrackMetadata::default().with_lyrics(&plain_only);
		assert_eq!(
			collect_vorbis_tags(&plain_meta),
			vec![(Cow::Borrowed("LYRICS"), "Only plain".to_string())]
		);
	}

	#[test]
	fn test_flac_tag_file() {
		let mut path = std::env::temp_dir();
		path.push(format!(
			"tss_tidal_flac_test_{}_{}.flac",
			std::process::id(),
			std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.unwrap()
				.as_nanos()
		));
		std::fs::write(&path, sample_flac_bytes()).unwrap();

		let meta = TrackMetadata::default().with_tag("TITLE", "FileSong");
		tag_file(&path, &meta).unwrap();
		let written = std::fs::read(&path).unwrap();
		let _ = std::fs::remove_file(&path);

		assert!(written.starts_with(b"fLaC"));
		assert!(written.windows(14).any(|w| w == b"TITLE=FileSong"));
		assert!(written.ends_with(b"\xff\xf8audio_payload_bytes"));
	}

	#[test]
	fn test_split_flac_metadata_zero_copy_tail() {
		let raw = Bytes::from(sample_flac_bytes());
		let raw_start = raw.as_ptr() as usize;
		let raw_end = raw_start + raw.len();
		let meta = TrackMetadata::default().with_tag("TITLE", "ZeroCopy");

		let (head, tail, delta) = split_flac_metadata(raw.clone(), &meta);
		let tail = tail.expect("expected audio tail slice");
		let tail_ptr = tail.as_ptr() as usize;
		assert!(tail_ptr >= raw_start && tail_ptr < raw_end);
		assert_eq!(tail.as_ref(), b"\xff\xf8audio_payload_bytes");

		let (combined, embed_delta) = embed_flac_metadata(raw, &meta);
		assert_eq!(delta, embed_delta);
		assert_eq!([head.as_ref(), tail.as_ref()].concat(), combined.as_ref());
	}

	#[test]
	fn test_build_picture_payload_rejects_non_image() {
		assert!(build_picture_payload(b"<html>not an image</html>").is_none());
	}
}
