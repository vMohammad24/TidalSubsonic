use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;

use super::{TagError, TrackMetadata};

const FILE_COPY_BUF_SIZE: usize = 64 * 1024;
const MAX_FLAC_BLOCK_LEN: usize = 0x00ff_ffff;
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn tag_bytes(data: Bytes, metadata: &TrackMetadata) -> Bytes {
	embed_flac_metadata(data, metadata).0
}

fn sibling_temp_path(path: &Path, prefix: &str) -> PathBuf {
	let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
	let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("audio");
	let tmp_name = format!(".{prefix}.{}.{}.{seq}.tmp", file_name, std::process::id());
	match path.parent() {
		Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
		_ => PathBuf::from(tmp_name),
	}
}

fn read_flac_header_from_file(file: &mut File) -> Result<Option<Vec<u8>>, TagError> {
	let mut magic = [0u8; 4];
	if let Err(err) = file.read_exact(&mut magic) {
		return if err.kind() == ErrorKind::UnexpectedEof {
			Ok(None)
		} else {
			Err(TagError::Io(err))
		};
	}
	if &magic != b"fLaC" {
		return Ok(None);
	}

	let mut header = Vec::with_capacity(4096);
	header.extend_from_slice(&magic);

	let mut block_hdr = [0u8; 4];
	loop {
		if let Err(err) = file.read_exact(&mut block_hdr) {
			return if err.kind() == ErrorKind::UnexpectedEof {
				Ok(None)
			} else {
				Err(TagError::Io(err))
			};
		}
		let is_last = (block_hdr[0] & 0x80) != 0;
		let len = ((block_hdr[1] as usize) << 16)
			| ((block_hdr[2] as usize) << 8)
			| (block_hdr[3] as usize);
		header.extend_from_slice(&block_hdr);
		let start = header.len();
		header.resize(start + len, 0);
		if let Err(err) = file.read_exact(&mut header[start..]) {
			return if err.kind() == ErrorKind::UnexpectedEof {
				Ok(None)
			} else {
				Err(TagError::Io(err))
			};
		}
		if is_last {
			return Ok(Some(header));
		}
	}
}

pub fn tag_file(path: &Path, metadata: &TrackMetadata) -> Result<(), TagError> {
	if metadata.is_empty() {
		return Ok(());
	}
	let mut file = OpenOptions::new().read(true).write(true).open(path)?;
	let Some(old_header) = read_flac_header_from_file(&mut file)? else {
		return Ok(());
	};
	let Some((new_header, old_pos)) = build_flac_header_bytes(&old_header, metadata) else {
		return Ok(());
	};
	if new_header.as_slice() == &old_header[..old_pos] {
		return Ok(());
	}

	if new_header.len() == old_pos {
		file.seek(SeekFrom::Start(0))?;
		file.write_all(&new_header)?;
		file.flush()?;
		return Ok(());
	}

	let permissions = file.metadata().ok().map(|m| m.permissions());
	file.seek(SeekFrom::Start(old_pos as u64))?;

	let tmp_path = sibling_temp_path(path, "tss_flac_tag");
	let write_result = (|| -> Result<(), TagError> {
		let tmp_file = OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&tmp_path)?;
		if let Some(perms) = permissions {
			let _ = tmp_file.set_permissions(perms);
		}
		let mut writer = BufWriter::with_capacity(FILE_COPY_BUF_SIZE, tmp_file);
		writer.write_all(&new_header)?;
		let mut buf = vec![0u8; FILE_COPY_BUF_SIZE];
		loop {
			let read = file.read(&mut buf)?;
			if read == 0 {
				break;
			}
			writer.write_all(&buf[..read])?;
		}
		writer.flush()?;
		Ok(())
	})();

	drop(file);
	if let Err(err) = write_result {
		let _ = std::fs::remove_file(&tmp_path);
		return Err(err);
	}

	if let Err(err) = std::fs::rename(&tmp_path, path) {
		let _ = std::fs::remove_file(&tmp_path);
		return Err(TagError::Io(err));
	}
	Ok(())
}

fn collect_vorbis_tags(metadata: &TrackMetadata) -> Vec<(&str, Cow<'_, str>)> {
	let mut tags: Vec<(&str, Cow<'_, str>)> = Vec::with_capacity(24);

	if let Some(title) = metadata.title.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("TITLE", Cow::Borrowed(title)));
	}
	for artist in &metadata.artists {
		if !artist.is_empty() {
			tags.push(("ARTIST", Cow::Borrowed(artist.as_str())));
		}
	}
	if let Some(album) = metadata.album.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("ALBUM", Cow::Borrowed(album)));
	}
	for album_artist in &metadata.album_artists {
		if !album_artist.is_empty() {
			tags.push(("ALBUMARTIST", Cow::Borrowed(album_artist.as_str())));
		}
	}
	if let Some(track_number) = metadata.track_number.filter(|n| *n > 0) {
		tags.push(("TRACKNUMBER", Cow::Owned(track_number.to_string())));
	}
	if let Some(track_total) = metadata.track_total.filter(|n| *n > 0) {
		tags.push(("TRACKTOTAL", Cow::Owned(track_total.to_string())));
	}
	if let Some(disc_number) = metadata.disc_number.filter(|n| *n > 0) {
		tags.push(("DISCNUMBER", Cow::Owned(disc_number.to_string())));
	}
	if let Some(disc_total) = metadata.disc_total.filter(|n| *n > 0) {
		tags.push(("DISCTOTAL", Cow::Owned(disc_total.to_string())));
	}
	if let Some(date) = metadata.date.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("DATE", Cow::Borrowed(date)));
		if let Some(year) = date.get(..4)
			&& year.bytes().all(|b| b.is_ascii_digit())
		{
			tags.push(("YEAR", Cow::Borrowed(year)));
		}
	}
	if let Some(isrc) = metadata.isrc.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("ISRC", Cow::Borrowed(isrc)));
	}
	if let Some(copyright) = metadata.copyright.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("COPYRIGHT", Cow::Borrowed(copyright)));
	}
	if let Some(barcode) = metadata.barcode.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("BARCODE", Cow::Borrowed(barcode)));
	}
	if let Some(release_type) = metadata.release_type.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("RELEASETYPE", Cow::Borrowed(release_type)));
	}
	if let Some(url) = metadata.url.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("URL", Cow::Borrowed(url)));
	}
	if let Some(bpm) = metadata.bpm.filter(|b| b.is_finite() && *b > 0.0) {
		tags.push(("BPM", Cow::Owned(bpm.to_string())));
	}
	if metadata.explicit {
		tags.push(("EXPLICIT", Cow::Borrowed("1")));
		tags.push(("ITUNESADVISORY", Cow::Borrowed("1")));
	}
	for (key, values) in [
		("COMPOSER", &metadata.composers),
		("LYRICIST", &metadata.lyricists),
		("PRODUCER", &metadata.producers),
		("MIXER", &metadata.mixers),
		("ENGINEER", &metadata.engineers),
		("CONDUCTOR", &metadata.conductors),
		("PERFORMER", &metadata.performers),
	] {
		for value in values {
			if !value.is_empty() {
				tags.push((key, Cow::Borrowed(value.as_str())));
			}
		}
	}
	if let Some(label) = metadata.label.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("LABEL", Cow::Borrowed(label)));
		tags.push(("ORGANIZATION", Cow::Borrowed(label)));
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
				key,
				Cow::Owned(if is_gain {
					format!("{value:.2} dB")
				} else {
					format!("{value:.6}")
				}),
			));
		}
	}

	if let Some(lyrics) = metadata.lyrics.as_deref().filter(|v| !v.is_empty()) {
		tags.push(("LYRICS", Cow::Borrowed(lyrics)));
	}
	if let Some(unsynced) = metadata
		.unsynced_lyrics
		.as_deref()
		.filter(|v| !v.is_empty())
	{
		tags.push(("UNSYNCEDLYRICS", Cow::Borrowed(unsynced)));
	}

	for (key, value) in &metadata.extra_tags {
		if !value.is_empty() {
			tags.push((key.as_ref(), Cow::Borrowed(value.as_str())));
		}
	}

	tags
}

fn vorbis_comment_payload_len(vendor: &str, tags: &[(&str, Cow<'_, str>)]) -> Option<usize> {
	let mut total = 4usize.checked_add(vendor.len())?.checked_add(4)?;
	for (key, value) in tags {
		let entry_len = key.len().checked_add(1)?.checked_add(value.len())?;
		total = total.checked_add(4)?.checked_add(entry_len)?;
		if total > MAX_FLAC_BLOCK_LEN {
			return None;
		}
	}
	(total <= MAX_FLAC_BLOCK_LEN).then_some(total)
}

fn write_vorbis_comment_payload(out: &mut Vec<u8>, vendor: &str, tags: &[(&str, Cow<'_, str>)]) {
	let vendor_bytes = vendor.as_bytes();
	out.extend_from_slice(&(vendor_bytes.len() as u32).to_le_bytes());
	out.extend_from_slice(vendor_bytes);
	out.extend_from_slice(&(tags.len() as u32).to_le_bytes());

	for (key, value) in tags {
		let key_bytes = key.as_bytes();
		let val_bytes = value.as_bytes();
		let entry_len = (key_bytes.len() + 1 + val_bytes.len()) as u32;
		out.extend_from_slice(&entry_len.to_le_bytes());
		out.extend_from_slice(key_bytes);
		out.push(b'=');
		out.extend_from_slice(val_bytes);
	}
}

fn parse_png_dimensions(image: &[u8]) -> Option<(u32, u32, u32)> {
	if image.len() < 26 || image.get(12..16) != Some(b"IHDR") {
		return None;
	}
	let width = u32::from_be_bytes(image[16..20].try_into().ok()?);
	let height = u32::from_be_bytes(image[20..24].try_into().ok()?);
	let bit_depth = u32::from(image[24]);
	let color_type = image[25];
	let channels = match color_type {
		0 | 3 => 1,
		2 => 3,
		4 => 2,
		6 => 4,
		_ => 0,
	};
	let depth = if color_type == 3 {
		bit_depth
	} else {
		bit_depth.saturating_mul(channels)
	};
	Some((width, height, depth))
}

fn parse_jpeg_dimensions(image: &[u8]) -> Option<(u32, u32, u32)> {
	if !image.starts_with(b"\xff\xd8") {
		return None;
	}
	let mut pos = 2usize;
	while pos + 1 < image.len() {
		while pos < image.len() && image[pos] != 0xff {
			pos += 1;
		}
		while pos < image.len() && image[pos] == 0xff {
			pos += 1;
		}
		let marker = *image.get(pos)?;
		pos += 1;
		if matches!(marker, 0x00 | 0x01 | 0xd0..=0xd8) {
			continue;
		}
		if matches!(marker, 0xd9 | 0xda) {
			break;
		}
		let seg_len = usize::from(u16::from_be_bytes([*image.get(pos)?, *image.get(pos + 1)?]));
		if seg_len < 2 || pos + seg_len > image.len() {
			break;
		}
		if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
			let bits_per_sample = u32::from(*image.get(pos + 2)?);
			let height = u32::from(u16::from_be_bytes([
				*image.get(pos + 3)?,
				*image.get(pos + 4)?,
			]));
			let width = u32::from(u16::from_be_bytes([
				*image.get(pos + 5)?,
				*image.get(pos + 6)?,
			]));
			let components = u32::from(*image.get(pos + 7)?);
			return Some((width, height, bits_per_sample.saturating_mul(components)));
		}
		pos += seg_len;
	}
	None
}

#[derive(Clone, Copy)]
struct PictureInfo<'a> {
	mime: &'static [u8],
	width: u32,
	height: u32,
	depth: u32,
	payload_len: usize,
	image: &'a [u8],
}

fn inspect_picture(image: &[u8]) -> Option<PictureInfo<'_>> {
	let (mime, (width, height, depth)): (&'static [u8], (u32, u32, u32)) =
		if image.starts_with(b"\x89PNG\r\n\x1a\n") {
			(
				b"image/png",
				parse_png_dimensions(image).unwrap_or((0, 0, 0)),
			)
		} else if image.starts_with(b"\xff\xd8\xff") {
			(
				b"image/jpeg",
				parse_jpeg_dimensions(image).unwrap_or((0, 0, 0)),
			)
		} else {
			return None;
		};

	let payload_len = (4 + 4 + mime.len() + 4 + 4 * 4 + 4).checked_add(image.len())?;
	if payload_len > MAX_FLAC_BLOCK_LEN {
		return None;
	}

	Some(PictureInfo {
		mime,
		width,
		height,
		depth,
		payload_len,
		image,
	})
}

fn write_picture_payload(out: &mut Vec<u8>, info: PictureInfo<'_>) {
	out.extend_from_slice(&3u32.to_be_bytes());
	out.extend_from_slice(&(info.mime.len() as u32).to_be_bytes());
	out.extend_from_slice(info.mime);
	out.extend_from_slice(&0u32.to_be_bytes());
	out.extend_from_slice(&info.width.to_be_bytes());
	out.extend_from_slice(&info.height.to_be_bytes());
	out.extend_from_slice(&info.depth.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());
	out.extend_from_slice(&(info.image.len() as u32).to_be_bytes());
	out.extend_from_slice(info.image);
}

#[cfg(test)]
fn build_picture_payload(image: &[u8]) -> Option<Vec<u8>> {
	let info = inspect_picture(image)?;
	let mut payload = Vec::with_capacity(info.payload_len);
	write_picture_payload(&mut payload, info);
	Some(payload)
}

fn push_block_header(out: &mut Vec<u8>, block_type: u8, is_last: bool, len: usize) {
	out.push(block_type | if is_last { 0x80 } else { 0 });
	out.push(((len >> 16) & 0xff) as u8);
	out.push(((len >> 8) & 0xff) as u8);
	out.push((len & 0xff) as u8);
}

fn build_flac_header_bytes(data: &[u8], metadata: &TrackMetadata) -> Option<(Vec<u8>, usize)> {
	if !data.starts_with(b"fLaC") {
		return None;
	}

	let vorbis_tags = collect_vorbis_tags(metadata);
	let vorbis_len = (!vorbis_tags.is_empty())
		.then(|| vorbis_comment_payload_len(&metadata.vendor, &vorbis_tags))
		.flatten();
	let picture_info = metadata.cover_art.as_deref().and_then(inspect_picture);
	if vorbis_len.is_none() && picture_info.is_none() {
		return None;
	}

	let mut existing_blocks: Vec<(u8, &[u8])> = Vec::with_capacity(4);
	let mut pos = 4usize;
	let mut found_last = false;

	while pos + 4 <= data.len() {
		let hdr = data[pos];
		let is_last = (hdr & 0x80) != 0;
		let block_type = hdr & 0x7f;
		let len = ((data[pos + 1] as usize) << 16)
			| ((data[pos + 2] as usize) << 8)
			| (data[pos + 3] as usize);
		pos += 4;

		if pos + len > data.len() {
			return None;
		}

		let replace_vorbis = block_type == 4 && vorbis_len.is_some();
		let replace_picture = block_type == 6 && picture_info.is_some();
		if !replace_vorbis && !replace_picture {
			existing_blocks.push((block_type, &data[pos..pos + len]));
		}
		pos += len;

		if is_last {
			found_last = true;
			break;
		}
	}

	if !found_last || existing_blocks.is_empty() {
		return None;
	}

	let total_blocks = existing_blocks.len()
		+ usize::from(vorbis_len.is_some())
		+ usize::from(picture_info.is_some());
	let existing_bytes: usize = existing_blocks.iter().map(|(_, b)| 4 + b.len()).sum();
	let extra_bytes =
		vorbis_len.map_or(0, |l| 4 + l) + picture_info.map_or(0, |info| 4 + info.payload_len);
	let mut out = Vec::with_capacity(4 + existing_bytes + extra_bytes);
	out.extend_from_slice(b"fLaC");

	let mut block_index = 0usize;
	for (block_type, payload) in existing_blocks {
		block_index += 1;
		push_block_header(
			&mut out,
			block_type,
			block_index == total_blocks,
			payload.len(),
		);
		out.extend_from_slice(payload);
	}

	if let Some(len) = vorbis_len {
		block_index += 1;
		push_block_header(&mut out, 4, block_index == total_blocks, len);
		write_vorbis_comment_payload(&mut out, &metadata.vendor, &vorbis_tags);
	}

	if let Some(info) = picture_info {
		block_index += 1;
		push_block_header(&mut out, 6, block_index == total_blocks, info.payload_len);
		write_picture_payload(&mut out, info);
	}

	Some((out, pos))
}

pub fn split_flac_metadata(
	first_chunk: Bytes,
	metadata: &TrackMetadata,
) -> (Bytes, Option<Bytes>, i64) {
	let Some((out, pos)) = build_flac_header_bytes(&first_chunk, metadata) else {
		return (first_chunk, None, 0);
	};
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
	use crate::models::{Album, Artist, Lyrics, PlaybackInfo, Track, TrackContributor};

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
			release_date: Some("2024-05-01".to_string()),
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
		let contributors = vec![
			TrackContributor {
				name: "Alice".to_string(),
				role: "Composer".to_string(),
			},
			TrackContributor {
				name: "Bob".to_string(),
				role: "Lyricist".to_string(),
			},
			TrackContributor {
				name: "Carol".to_string(),
				role: "Producer".to_string(),
			},
			TrackContributor {
				name: "Dave".to_string(),
				role: "Mixing Engineer".to_string(),
			},
			TrackContributor {
				name: "Eve".to_string(),
				role: "Mastering Engineer".to_string(),
			},
			TrackContributor {
				name: "Frank".to_string(),
				role: "Conductor".to_string(),
			},
			TrackContributor {
				name: "Grace".to_string(),
				role: "Vocals".to_string(),
			},
			TrackContributor {
				name: "Acme Records".to_string(),
				role: "Record Label".to_string(),
			},
		];

		let meta =
			TrackMetadata::from_track_and_album(&track, &album, &PlaybackInfo::default(), None)
				.with_vendor("custom-dl")
				.with_tag("CUSTOM_TAG".to_string(), "value")
				.with_tag("EMPTY_TAG", "")
				.with_lyrics(&synced_lyrics)
				.with_contributors(&contributors);

		let tags = collect_vorbis_tags(&meta);
		assert_eq!(meta.vendor, "custom-dl");
		assert!(tags.contains(&("TITLE", Cow::Borrowed("Downloader Track (2024 Remaster)"))));
		assert!(tags.contains(&("ARTIST", Cow::Borrowed("Artist One"))));
		assert!(tags.contains(&("ARTIST", Cow::Borrowed("Artist Two"))));
		assert!(tags.contains(&("ALBUMARTIST", Cow::Borrowed("Album Artist"))));
		assert!(tags.contains(&("TRACKTOTAL", Cow::Borrowed("10"))));
		assert!(tags.contains(&("DISCTOTAL", Cow::Borrowed("2"))));
		assert!(tags.contains(&("DATE", Cow::Borrowed("2024-05-01"))));
		assert!(tags.contains(&("YEAR", Cow::Borrowed("2024"))));
		assert!(tags.contains(&("ISRC", Cow::Borrowed("USRC12345678"))));
		assert!(tags.contains(&("COPYRIGHT", Cow::Borrowed("(P) Track Copyright"))));
		assert!(tags.contains(&("BARCODE", Cow::Borrowed("0123456789012"))));
		assert!(tags.contains(&("RELEASETYPE", Cow::Borrowed("ALBUM"))));
		assert!(tags.contains(&("URL", Cow::Borrowed("https://tidal.com/track/2"))));
		assert!(tags.contains(&("BPM", Cow::Borrowed("128"))));
		assert!(tags.contains(&("EXPLICIT", Cow::Borrowed("1"))));
		assert!(tags.contains(&("ITUNESADVISORY", Cow::Borrowed("1"))));
		assert!(tags.contains(&("COMPOSER", Cow::Borrowed("Alice"))));
		assert!(tags.contains(&("LYRICIST", Cow::Borrowed("Bob"))));
		assert!(tags.contains(&("PRODUCER", Cow::Borrowed("Carol"))));
		assert!(tags.contains(&("MIXER", Cow::Borrowed("Dave"))));
		assert!(tags.contains(&("ENGINEER", Cow::Borrowed("Eve"))));
		assert!(tags.contains(&("CONDUCTOR", Cow::Borrowed("Frank"))));
		assert!(tags.contains(&("PERFORMER", Cow::Borrowed("Grace (Vocals)"))));
		assert!(tags.contains(&("LABEL", Cow::Borrowed("Acme Records"))));
		assert!(tags.contains(&("ORGANIZATION", Cow::Borrowed("Acme Records"))));
		assert!(tags.contains(&("CUSTOM_TAG", Cow::Borrowed("value"))));
		assert!(!tags.iter().any(|(k, _)| *k == "EMPTY_TAG"));
		assert!(tags.contains(&("LYRICS", Cow::Borrowed("[00:01.00] Synced line"))));
		assert!(tags.contains(&("UNSYNCEDLYRICS", Cow::Borrowed("Plain line"))));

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
			vec![("LYRICS", Cow::Borrowed("Only plain"))]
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
	fn test_build_picture_payload_parses_dimensions_and_rejects_non_image() {
		assert!(build_picture_payload(b"<html>not an image</html>").is_none());

		let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
		png.extend_from_slice(&13u32.to_be_bytes());
		png.extend_from_slice(b"IHDR");
		png.extend_from_slice(&1280u32.to_be_bytes());
		png.extend_from_slice(&720u32.to_be_bytes());
		png.push(8);
		png.push(2);
		let png_block = build_picture_payload(&png).unwrap();
		let off = 4 + 4 + b"image/png".len() + 4;
		assert_eq!(
			u32::from_be_bytes(png_block[off..off + 4].try_into().unwrap()),
			1280
		);
		assert_eq!(
			u32::from_be_bytes(png_block[off + 4..off + 8].try_into().unwrap()),
			720
		);
		assert_eq!(
			u32::from_be_bytes(png_block[off + 8..off + 12].try_into().unwrap()),
			24
		);

		let mut jpg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0];
		jpg.extend_from_slice(&17u16.to_be_bytes());
		jpg.push(8);
		jpg.extend_from_slice(&750u16.to_be_bytes());
		jpg.extend_from_slice(&750u16.to_be_bytes());
		jpg.push(3);
		jpg.extend_from_slice(&[0u8; 9]);
		let jpg_block = build_picture_payload(&jpg).unwrap();
		let off = 4 + 4 + b"image/jpeg".len() + 4;
		assert_eq!(
			u32::from_be_bytes(jpg_block[off..off + 4].try_into().unwrap()),
			750
		);
		assert_eq!(
			u32::from_be_bytes(jpg_block[off + 4..off + 8].try_into().unwrap()),
			750
		);
		assert_eq!(
			u32::from_be_bytes(jpg_block[off + 8..off + 12].try_into().unwrap()),
			24
		);
	}

	#[test]
	fn test_flac_tag_file_in_place_same_size_and_resized() {
		let mut path = std::env::temp_dir();
		path.push(format!(
			"tss_tidal_flac_inplace_{}_{}.flac",
			std::process::id(),
			std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.unwrap()
				.as_nanos()
		));
		std::fs::write(&path, sample_flac_bytes()).unwrap();

		let meta_a = TrackMetadata::default().with_tag("TITLE", "SongAAAA");
		tag_file(&path, &meta_a).unwrap();
		let after_a = std::fs::read(&path).unwrap();
		assert!(after_a.windows(14).any(|w| w == b"TITLE=SongAAAA"));
		assert!(after_a.ends_with(b"\xff\xf8audio_payload_bytes"));

		// Same exact byte length replacement must still update in-place.
		let meta_b = TrackMetadata::default().with_tag("TITLE", "SongBBBB");
		tag_file(&path, &meta_b).unwrap();
		let after_b = std::fs::read(&path).unwrap();
		assert_eq!(after_a.len(), after_b.len());
		assert!(after_b.windows(14).any(|w| w == b"TITLE=SongBBBB"));
		assert!(!after_b.windows(14).any(|w| w == b"TITLE=SongAAAA"));
		assert!(after_b.ends_with(b"\xff\xf8audio_payload_bytes"));

		// Re-tagging with identical metadata is a safe no-op.
		tag_file(&path, &meta_b).unwrap();
		assert_eq!(std::fs::read(&path).unwrap(), after_b);

		let _ = std::fs::remove_file(&path);
	}

	#[test]
	fn test_with_lyrics_owned_and_case_insensitive_helpers() {
		use super::super::AudioFormat;

		assert_eq!(
			AudioFormat::from_content_type("AUDIO/X-FLAC"),
			Some(AudioFormat::Flac)
		);
		assert_eq!(
			AudioFormat::from_content_type("Audio/MP4; codecs=\"mp4a.40.2\""),
			Some(AudioFormat::Mp4)
		);
		assert_eq!(
			AudioFormat::from_content_type("audio/AAC"),
			Some(AudioFormat::Mp4)
		);
		assert_eq!(AudioFormat::from_content_type("audio/mpeg"), None);

		let meta = TrackMetadata::default()
			.with_lyrics_owned(Lyrics {
				track_id: 1,
				lyrics: "Plain line".to_string(),
				subtitles: "[00:01.00] Synced line".to_string(),
				..Default::default()
			})
			.with_contributors(&[
				TrackContributor {
					name: "Grace".to_string(),
					role: "Vocals".to_string(),
				},
				TrackContributor {
					name: "Grace".to_string(),
					role: "Vocals".to_string(),
				},
				TrackContributor {
					name: "Alice".to_string(),
					role: "COMPOSER".to_string(),
				},
			]);
		assert_eq!(meta.lyrics.as_deref(), Some("[00:01.00] Synced line"));
		assert_eq!(meta.unsynced_lyrics.as_deref(), Some("Plain line"));
		assert_eq!(meta.performers, vec!["Grace (Vocals)"]);
		assert_eq!(meta.composers, vec!["Alice"]);
	}
}
