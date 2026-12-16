use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Cursor, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use mp4ameta::{AdvisoryRating, Data, DataIdent, Img, Userdata, WriteConfig};

use super::{TagError, TrackMetadata};

const MP4_WRITE_CONFIG: WriteConfig = WriteConfig {
	write_meta_items: true,
	write_chapter_list: false,
	write_chapter_track: false,
	..WriteConfig::NONE
};

const STUB_MDAT: [u8; 8] = [0, 0, 0, 8, b'm', b'd', b'a', b't'];
const FILE_COPY_BUF_SIZE: usize = 64 * 1024;
const MAX_FAST_START_MOOV_PREFIX: u64 = 64 * 1024 * 1024;
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mp4PrefixLayout {
	MoovReady { moov_end: usize },
	NeedMoreBytes,
	MdatBeforeMoov,
	Unsupported,
}

pub(crate) fn inspect_mp4_prefix(data: &[u8]) -> Mp4PrefixLayout {
	if data.len() < 8 {
		return Mp4PrefixLayout::NeedMoreBytes;
	}
	if &data[4..8] != b"ftyp" {
		return Mp4PrefixLayout::Unsupported;
	}

	let mut pos = 0usize;
	while pos < data.len() {
		let rem = data.len() - pos;
		if rem < 8 {
			return Mp4PrefixLayout::NeedMoreBytes;
		}
		let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
		let fourcc = &data[pos + 4..pos + 8];
		let box_len = match size32 {
			0 => return Mp4PrefixLayout::Unsupported,
			1 => {
				if rem < 16 {
					return Mp4PrefixLayout::NeedMoreBytes;
				}
				let ext = u64::from_be_bytes([
					data[pos + 8],
					data[pos + 9],
					data[pos + 10],
					data[pos + 11],
					data[pos + 12],
					data[pos + 13],
					data[pos + 14],
					data[pos + 15],
				]);
				let Ok(ext_usize) = usize::try_from(ext) else {
					return Mp4PrefixLayout::Unsupported;
				};
				if ext_usize < 16 {
					return Mp4PrefixLayout::Unsupported;
				}
				ext_usize
			}
			n if n < 8 => return Mp4PrefixLayout::Unsupported,
			n => n as usize,
		};

		let Some(next_pos) = pos.checked_add(box_len) else {
			return Mp4PrefixLayout::Unsupported;
		};

		if fourcc == b"mdat" {
			return Mp4PrefixLayout::MdatBeforeMoov;
		}
		if fourcc == b"moov" {
			return if next_pos <= data.len() {
				Mp4PrefixLayout::MoovReady { moov_end: next_pos }
			} else {
				Mp4PrefixLayout::NeedMoreBytes
			};
		}
		if next_pos > data.len() {
			return Mp4PrefixLayout::NeedMoreBytes;
		}
		pos = next_pos;
	}

	Mp4PrefixLayout::NeedMoreBytes
}

fn copy_from_chunks(chunks: &[Bytes], mut offset: usize, dst: &mut [u8]) -> bool {
	let mut written = 0usize;
	for chunk in chunks {
		if offset >= chunk.len() {
			offset -= chunk.len();
			continue;
		}
		let avail = chunk.len() - offset;
		let take = avail.min(dst.len() - written);
		dst[written..written + take].copy_from_slice(&chunk[offset..offset + take]);
		written += take;
		offset = 0;
		if written == dst.len() {
			return true;
		}
	}
	false
}

pub(crate) fn inspect_chunks_mp4_prefix(chunks: &[Bytes], total_len: usize) -> Mp4PrefixLayout {
	if chunks.len() == 1 {
		return inspect_mp4_prefix(&chunks[0]);
	}
	if total_len < 8 {
		return Mp4PrefixLayout::NeedMoreBytes;
	}

	let mut pos = 0usize;
	let mut hdr = [0u8; 8];
	while pos < total_len {
		let rem = total_len - pos;
		if rem < 8 {
			return Mp4PrefixLayout::NeedMoreBytes;
		}
		if !copy_from_chunks(chunks, pos, &mut hdr) {
			return Mp4PrefixLayout::NeedMoreBytes;
		}
		let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
		let fourcc = &hdr[4..8];
		if pos == 0 && fourcc != b"ftyp" {
			return Mp4PrefixLayout::Unsupported;
		}
		let box_len = match size32 {
			0 => return Mp4PrefixLayout::Unsupported,
			1 => {
				if rem < 16 {
					return Mp4PrefixLayout::NeedMoreBytes;
				}
				let mut ext_bytes = [0u8; 8];
				if !copy_from_chunks(chunks, pos + 8, &mut ext_bytes) {
					return Mp4PrefixLayout::NeedMoreBytes;
				}
				let ext = u64::from_be_bytes(ext_bytes);
				let Ok(ext_usize) = usize::try_from(ext) else {
					return Mp4PrefixLayout::Unsupported;
				};
				if ext_usize < 16 {
					return Mp4PrefixLayout::Unsupported;
				}
				ext_usize
			}
			n if n < 8 => return Mp4PrefixLayout::Unsupported,
			n => n as usize,
		};

		let Some(next_pos) = pos.checked_add(box_len) else {
			return Mp4PrefixLayout::Unsupported;
		};

		if fourcc == b"mdat" {
			return Mp4PrefixLayout::MdatBeforeMoov;
		}
		if fourcc == b"moov" {
			return if next_pos <= total_len {
				Mp4PrefixLayout::MoovReady { moov_end: next_pos }
			} else {
				Mp4PrefixLayout::NeedMoreBytes
			};
		}
		if next_pos > total_len {
			return Mp4PrefixLayout::NeedMoreBytes;
		}
		pos = next_pos;
	}

	Mp4PrefixLayout::NeedMoreBytes
}

pub(crate) fn split_chunks_at(chunks: Vec<Bytes>, split_pos: usize) -> (Vec<u8>, Vec<Bytes>) {
	let mut prefix = Vec::with_capacity(split_pos);
	let mut tail = Vec::new();
	let mut remaining = split_pos;
	for chunk in chunks {
		if remaining == 0 {
			if !chunk.is_empty() {
				tail.push(chunk);
			}
		} else if chunk.len() <= remaining {
			prefix.extend_from_slice(&chunk);
			remaining -= chunk.len();
		} else {
			prefix.extend_from_slice(&chunk[..remaining]);
			tail.push(chunk.slice(remaining..));
			remaining = 0;
		}
	}
	(prefix, tail)
}

pub(crate) fn has_top_level_mdat_after(data: &[u8], start: usize) -> Result<bool, ()> {
	let mut pos = start;
	let mut seen_mdat = false;
	while pos < data.len() {
		let rem = data.len() - pos;
		if rem < 8 {
			return Err(());
		}
		let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
		let fourcc = &data[pos + 4..pos + 8];
		if fourcc == b"moov" {
			return Err(());
		}
		let box_len = match size32 {
			0 => rem,
			1 => {
				if rem < 16 {
					return Err(());
				}
				let ext = u64::from_be_bytes([
					data[pos + 8],
					data[pos + 9],
					data[pos + 10],
					data[pos + 11],
					data[pos + 12],
					data[pos + 13],
					data[pos + 14],
					data[pos + 15],
				]);
				let ext_usize = usize::try_from(ext).map_err(|_| ())?;
				if ext_usize < 16 {
					return Err(());
				}
				ext_usize
			}
			n if n < 8 => return Err(()),
			n => n as usize,
		};
		let next_pos = pos.checked_add(box_len).ok_or(())?;
		if next_pos > data.len() {
			return Err(());
		}
		if fourcc == b"mdat" {
			seen_mdat = true;
		}
		pos = next_pos;
	}
	Ok(seen_mdat)
}

pub(crate) fn estimated_tag_overhead(metadata: &TrackMetadata) -> usize {
	let cover = metadata.cover_art.as_ref().map_or(0, Bytes::len);
	let lyrics = metadata.lyrics.as_ref().map_or(0, String::len)
		+ metadata.unsynced_lyrics.as_ref().map_or(0, String::len);
	4096usize.saturating_add(cover).saturating_add(lyrics)
}

pub(crate) fn tag_moov_prefix_with_userdata(
	prefix: &[u8],
	userdata: &Userdata,
	extra_hint: usize,
) -> Result<Vec<u8>, TagError> {
	let mut buf = Vec::with_capacity(
		prefix
			.len()
			.saturating_add(STUB_MDAT.len())
			.saturating_add(extra_hint),
	);
	buf.extend_from_slice(prefix);
	buf.extend_from_slice(&STUB_MDAT);

	let mut cursor = Cursor::new(buf);
	userdata.write_with(&mut cursor, &MP4_WRITE_CONFIG)?;
	let mut out = cursor.into_inner();
	if !out.ends_with(&STUB_MDAT) {
		return Err(TagError::Io(std::io::Error::new(
			ErrorKind::InvalidData,
			"mp4 prefix tagging corrupted sentinel mdat",
		)));
	}
	out.truncate(out.len() - STUB_MDAT.len());
	Ok(out)
}

pub(crate) fn tag_moov_prefix(
	prefix: &[u8],
	metadata: &TrackMetadata,
) -> Result<Vec<u8>, TagError> {
	let userdata = build_mp4_userdata(metadata);
	tag_moov_prefix_with_userdata(prefix, &userdata, estimated_tag_overhead(metadata))
}

pub(crate) fn split_mp4_prefix(
	chunk: Bytes,
	moov_end: usize,
	metadata: &TrackMetadata,
) -> Result<(Bytes, Option<Bytes>, i64), (Bytes, TagError)> {
	match tag_moov_prefix(&chunk[..moov_end], metadata) {
		Ok(tagged_prefix) => {
			let delta = tagged_prefix.len() as i64 - moov_end as i64;
			let tail = (moov_end < chunk.len()).then(|| chunk.slice(moov_end..));
			Ok((Bytes::from(tagged_prefix), tail, delta))
		}
		Err(err) => Err((chunk, err)),
	}
}

pub(crate) fn tag_vec_with_userdata(
	mut buf: Vec<u8>,
	userdata: &Userdata,
	extra_hint: usize,
) -> Result<Vec<u8>, (Vec<u8>, TagError)> {
	let layout = inspect_mp4_prefix(&buf);
	if let Mp4PrefixLayout::MoovReady { moov_end } = layout
		&& has_top_level_mdat_after(&buf, moov_end) == Ok(true)
	{
		let tagged_prefix =
			match tag_moov_prefix_with_userdata(&buf[..moov_end], userdata, extra_hint) {
				Ok(prefix) => prefix,
				Err(err) => return Err((buf, err)),
			};
		let old_len = buf.len();
		let tail_len = old_len - moov_end;
		let new_len = tagged_prefix.len() + tail_len;
		if new_len > old_len {
			buf.reserve_exact(new_len - old_len);
			buf.resize(new_len, 0);
			buf.copy_within(moov_end..old_len, tagged_prefix.len());
		} else {
			buf.copy_within(moov_end..old_len, tagged_prefix.len());
			buf.truncate(new_len);
		}
		buf[..tagged_prefix.len()].copy_from_slice(&tagged_prefix);
		return Ok(buf);
	}

	if matches!(layout, Mp4PrefixLayout::MdatBeforeMoov) {
		buf.reserve_exact(extra_hint);
	}
	let mut cursor = Cursor::new(buf);
	match userdata.write_with(&mut cursor, &MP4_WRITE_CONFIG) {
		Ok(()) => Ok(cursor.into_inner()),
		Err(err) => Err((cursor.into_inner(), TagError::Mp4(err))),
	}
}

pub fn tag_vec(buf: Vec<u8>, metadata: &TrackMetadata) -> Result<Vec<u8>, (Vec<u8>, TagError)> {
	if metadata.is_empty() {
		return Ok(buf);
	}
	let userdata = build_mp4_userdata(metadata);
	tag_vec_with_userdata(buf, &userdata, estimated_tag_overhead(metadata))
}

pub fn tag_bytes(data: Bytes, metadata: &TrackMetadata) -> Result<Bytes, TagError> {
	if metadata.is_empty() {
		return Ok(data);
	}
	if let Mp4PrefixLayout::MoovReady { moov_end } = inspect_mp4_prefix(&data)
		&& has_top_level_mdat_after(&data, moov_end) == Ok(true)
	{
		let tagged_prefix = tag_moov_prefix(&data[..moov_end], metadata)?;
		let tail = &data[moov_end..];
		let mut out = Vec::with_capacity(tagged_prefix.len() + tail.len());
		out.extend_from_slice(&tagged_prefix);
		out.extend_from_slice(tail);
		return Ok(Bytes::from(out));
	}

	let extra_hint = estimated_tag_overhead(metadata);
	let mut buf = Vec::with_capacity(data.len().saturating_add(extra_hint));
	buf.extend_from_slice(&data);
	let userdata = build_mp4_userdata(metadata);
	tag_vec_with_userdata(buf, &userdata, extra_hint)
		.map(Bytes::from)
		.map_err(|(_, err)| err)
}

fn inspect_file_fast_start_moov_end(file: &mut File) -> std::io::Result<Option<usize>> {
	let file_len = file.seek(SeekFrom::End(0))?;
	file.seek(SeekFrom::Start(0))?;

	let mut pos = 0u64;
	let mut moov_end: Option<u64> = None;
	let mut seen_mdat = false;
	let mut hdr = [0u8; 8];

	while pos < file_len {
		let rem = file_len - pos;
		if rem < 8 {
			return Ok(None);
		}
		file.read_exact(&mut hdr)?;
		let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
		let fourcc = &hdr[4..8];
		if pos == 0 && fourcc != b"ftyp" {
			return Ok(None);
		}
		let box_len = match size32 {
			0 => rem,
			1 => {
				if rem < 16 {
					return Ok(None);
				}
				let mut ext_bytes = [0u8; 8];
				file.read_exact(&mut ext_bytes)?;
				let ext = u64::from_be_bytes(ext_bytes);
				if ext < 16 {
					return Ok(None);
				}
				ext
			}
			n if n < 8 => return Ok(None),
			n => u64::from(n),
		};
		let Some(next_pos) = pos.checked_add(box_len) else {
			return Ok(None);
		};
		if next_pos > file_len {
			return Ok(None);
		}

		match fourcc {
			b"mdat" => {
				if moov_end.is_none() {
					return Ok(None);
				}
				seen_mdat = true;
			}
			b"moov" => {
				if moov_end.is_some() || size32 == 0 || next_pos > MAX_FAST_START_MOOV_PREFIX {
					return Ok(None);
				}
				moov_end = Some(next_pos);
			}
			_ => {}
		}

		pos = next_pos;
		if pos < file_len {
			file.seek(SeekFrom::Start(pos))?;
		}
	}

	if seen_mdat {
		Ok(moov_end.and_then(|end| usize::try_from(end).ok()))
	} else {
		Ok(None)
	}
}

fn sibling_temp_path(path: &Path) -> PathBuf {
	let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
	let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("audio");
	let tmp_name = format!(
		".tss_mp4_tag.{}.{}.{seq}.tmp",
		file_name,
		std::process::id()
	);
	match path.parent() {
		Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
		_ => PathBuf::from(tmp_name),
	}
}

pub fn tag_file(path: &Path, metadata: &TrackMetadata) -> Result<(), TagError> {
	if metadata.is_empty() {
		return Ok(());
	}
	let userdata = build_mp4_userdata(metadata);
	let mut file = OpenOptions::new().read(true).write(true).open(path)?;
	if let Some(moov_end) = inspect_file_fast_start_moov_end(&mut file)? {
		file.seek(SeekFrom::Start(0))?;
		let mut prefix = vec![0u8; moov_end];
		file.read_exact(&mut prefix)?;
		let tagged_prefix =
			tag_moov_prefix_with_userdata(&prefix, &userdata, estimated_tag_overhead(metadata))?;
		if tagged_prefix.len() == moov_end {
			file.seek(SeekFrom::Start(0))?;
			file.write_all(&tagged_prefix)?;
			file.flush()?;
			return Ok(());
		}

		let permissions = file.metadata().ok().map(|m| m.permissions());
		file.seek(SeekFrom::Start(moov_end as u64))?;
		let tmp_path = sibling_temp_path(path);
		let write_result = (|| -> Result<(), TagError> {
			let tmp_file = OpenOptions::new()
				.write(true)
				.create_new(true)
				.open(&tmp_path)?;
			if let Some(perms) = permissions {
				let _ = tmp_file.set_permissions(perms);
			}
			let mut writer = BufWriter::with_capacity(FILE_COPY_BUF_SIZE, tmp_file);
			writer.write_all(&tagged_prefix)?;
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
		return Ok(());
	}

	userdata.write_with(&mut file, &MP4_WRITE_CONFIG)?;
	Ok(())
}

pub fn build_mp4_userdata(metadata: &TrackMetadata) -> Userdata {
	let mut userdata = Userdata::default();

	if let Some(title) = metadata.title.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_title(title);
	}
	if !metadata.artists.is_empty() {
		userdata.set_artists(metadata.artists.iter().filter(|a| !a.is_empty()).cloned());
	}
	if let Some(album) = metadata.album.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_album(album);
	}
	if !metadata.album_artists.is_empty() {
		userdata.set_album_artists(
			metadata
				.album_artists
				.iter()
				.filter(|a| !a.is_empty())
				.cloned(),
		);
	}

	match (
		metadata.track_number.and_then(|n| u16::try_from(n).ok()),
		metadata.track_total.and_then(|n| u16::try_from(n).ok()),
	) {
		(Some(num), Some(total)) if num > 0 && total > 0 => userdata.set_track(num, total),
		(Some(num), _) if num > 0 => userdata.set_track_number(num),
		(_, Some(total)) if total > 0 => userdata.set_total_tracks(total),
		_ => {}
	}

	match (
		metadata.disc_number.and_then(|n| u16::try_from(n).ok()),
		metadata.disc_total.and_then(|n| u16::try_from(n).ok()),
	) {
		(Some(num), Some(total)) if num > 0 && total > 0 => userdata.set_disc(num, total),
		(Some(num), _) if num > 0 => userdata.set_disc_number(num),
		(_, Some(total)) if total > 0 => userdata.set_total_discs(total),
		_ => {}
	}

	if let Some(date) = metadata.date.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_year(date);
	}
	if let Some(isrc) = metadata.isrc.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_isrc(isrc);
	}
	if let Some(copyright) = metadata.copyright.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_copyright(copyright);
	}
	if let Some(bpm) = metadata.bpm.filter(|b| b.is_finite() && *b > 0.0) {
		let rounded = bpm.round();
		if rounded <= f64::from(u16::MAX) {
			let bpm_u16 = rounded as u16;
			if bpm_u16 > 0 {
				userdata.set_bpm(bpm_u16);
			}
		}
	}
	if metadata.explicit {
		userdata.set_advisory_rating(AdvisoryRating::Explicit);
	}
	if !metadata.vendor.is_empty() {
		userdata.set_encoder(metadata.vendor.as_ref());
	}
	if let Some(lyrics) = metadata
		.lyrics
		.as_deref()
		.or(metadata.unsynced_lyrics.as_deref())
		.filter(|v| !v.is_empty())
	{
		userdata.set_lyrics(lyrics);
	}

	if let Some(image) = metadata.cover_art.as_deref() {
		if image.starts_with(b"\xff\xd8\xff") {
			userdata.set_artwork(Img::jpeg(image.to_vec()));
		} else if image.starts_with(b"\x89PNG\r\n\x1a\n") {
			userdata.set_artwork(Img::png(image.to_vec()));
		}
	}

	if !metadata.composers.is_empty() {
		userdata.set_composers(metadata.composers.iter().filter(|c| !c.is_empty()).cloned());
	}
	if !metadata.lyricists.is_empty() {
		userdata.set_lyricists(metadata.lyricists.iter().filter(|l| !l.is_empty()).cloned());
	}
	if let Some(label) = metadata.label.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_label(label);
	}
	for (key, values) in [
		("PRODUCER", &metadata.producers),
		("MIXER", &metadata.mixers),
		("ENGINEER", &metadata.engineers),
		("CONDUCTOR", &metadata.conductors),
		("PERFORMER", &metadata.performers),
	] {
		for value in values {
			if !value.is_empty() {
				userdata.add_data(
					DataIdent::freeform("com.apple.iTunes", key),
					Data::Utf8(value.clone()),
				);
			}
		}
	}

	if let Some(barcode) = metadata.barcode.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_data(
			DataIdent::freeform("com.apple.iTunes", "BARCODE"),
			Data::Utf8(barcode.to_string()),
		);
	}
	if let Some(release_type) = metadata.release_type.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_data(
			DataIdent::freeform("com.apple.iTunes", "RELEASETYPE"),
			Data::Utf8(release_type.to_string()),
		);
	}
	if let Some(url) = metadata.url.as_deref().filter(|v| !v.is_empty()) {
		userdata.set_data(
			DataIdent::freeform("com.apple.iTunes", "URL"),
			Data::Utf8(url.to_string()),
		);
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
			let formatted = if is_gain {
				format!("{value:.2} dB")
			} else {
				format!("{value:.6}")
			};
			userdata.set_data(
				DataIdent::freeform("com.apple.iTunes", key),
				Data::Utf8(formatted),
			);
		}
	}

	for (key, value) in &metadata.extra_tags {
		if !value.is_empty() {
			userdata.set_data(
				DataIdent::freeform("com.apple.iTunes", key.clone()),
				Data::Utf8(value.clone()),
			);
		}
	}

	userdata
}

#[cfg(test)]
mod tests {
	use super::super::tag_bytes_auto;
	use super::*;
	use crate::models::{Album, Artist, Lyrics, PlaybackInfo, Track, TrackContributor};

	fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
		let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
		out.extend_from_slice(fourcc);
		out.extend_from_slice(payload);
		out
	}

	fn full_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
		let mut payload = vec![0u8; 4];
		payload.extend_from_slice(body);
		mp4_box(fourcc, &payload)
	}

	fn build_minimal_m4a(mdat_payload: &[u8]) -> Vec<u8> {
		let ftyp = mp4_box(b"ftyp", b"M4A \0\0\0\0M4A mp42isom");

		let mut mvhd_body = vec![0u8; 96];
		mvhd_body[8..12].copy_from_slice(&44_100u32.to_be_bytes());
		mvhd_body[12..16].copy_from_slice(&44_100u32.to_be_bytes());
		let mvhd = full_box(b"mvhd", &mvhd_body);

		let mut mdhd_body = vec![0u8; 20];
		mdhd_body[8..12].copy_from_slice(&44_100u32.to_be_bytes());
		mdhd_body[12..16].copy_from_slice(&44_100u32.to_be_bytes());
		let mdhd = full_box(b"mdhd", &mdhd_body);

		let mut hdlr_body = vec![0u8; 21];
		hdlr_body[4..8].copy_from_slice(b"soun");
		let hdlr = full_box(b"hdlr", &hdlr_body);

		let stsd = full_box(b"stsd", &[0u8; 4]);
		let stts = full_box(b"stts", &[0u8; 4]);
		let stsc = full_box(b"stsc", &[0u8; 4]);
		let stsz = full_box(b"stsz", &[0u8; 8]);
		let placeholder_stco =
			full_box(b"stco", &[&1u32.to_be_bytes()[..], &[0u8; 4][..]].concat());

		let mut tkhd_body = vec![0u8; 80];
		tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes());
		let tkhd = full_box(b"tkhd", &tkhd_body);

		let build_moov = |stco: Vec<u8>| {
			let stbl = mp4_box(
				b"stbl",
				&[stsd.clone(), stts.clone(), stsc.clone(), stsz.clone(), stco].concat(),
			);
			let minf = mp4_box(b"minf", &stbl);
			let mdia = mp4_box(b"mdia", &[mdhd.clone(), hdlr.clone(), minf].concat());
			let trak = mp4_box(b"trak", &[tkhd.clone(), mdia].concat());
			mp4_box(b"moov", &[mvhd.clone(), trak].concat())
		};

		let moov_placeholder = build_moov(placeholder_stco);
		let mdat_data_offset = (ftyp.len() + moov_placeholder.len() + 8) as u32;
		let real_stco = full_box(
			b"stco",
			&[&1u32.to_be_bytes()[..], &mdat_data_offset.to_be_bytes()[..]].concat(),
		);
		let moov = build_moov(real_stco);
		let mdat = mp4_box(b"mdat", mdat_payload);
		[ftyp, moov, mdat].concat()
	}

	fn build_minimal_fmp4(mdat_payload: &[u8]) -> Vec<u8> {
		let ftyp = mp4_box(b"ftyp", b"iso5\0\0\0\0iso5dash");
		let mut mvhd_body = vec![0u8; 96];
		mvhd_body[8..12].copy_from_slice(&44_100u32.to_be_bytes());
		let mvhd = full_box(b"mvhd", &mvhd_body);
		let moov = mp4_box(b"moov", &mvhd);
		let moof = mp4_box(b"moof", &[0u8; 16]);
		let mdat = mp4_box(b"mdat", mdat_payload);
		[ftyp, moov, moof, mdat].concat()
	}

	fn sample_metadata() -> TrackMetadata {
		let track = Track {
			id: 42,
			title: "Midnight City".to_string(),
			version: Some("Single Edit".to_string()),
			track_number: 2,
			volume_number: 1,
			explicit: true,
			isrc: Some("FR1234567890".to_string()),
			copyright: Some("(P) 2024 Label".to_string()),
			bpm: Some(105.4),
			url: "https://tidal.com/track/42".to_string(),
			artists: vec![
				Artist {
					id: 1,
					name: "M83".to_string(),
					..Default::default()
				},
				Artist {
					id: 2,
					name: "Guest".to_string(),
					..Default::default()
				},
			],
			..Default::default()
		};
		let album = Album {
			id: 7,
			title: "Hurry Up".to_string(),
			number_of_tracks: Some(15),
			number_of_volumes: Some(2),
			release_date: Some("2011-10-18".to_string()),
			upc: Some("886443000000".to_string()),
			album_type: Some("ALBUM".to_string()),
			artists: Some(vec![Artist {
				id: 1,
				name: "M83".to_string(),
				..Default::default()
			}]),
			..Default::default()
		};
		let info = PlaybackInfo {
			track_replay_gain: Some(-7.5),
			track_peak_amplitude: Some(0.95),
			album_replay_gain: Some(-6.25),
			album_peak_amplitude: Some(0.99),
			..Default::default()
		};
		let lyrics = Lyrics {
			track_id: 42,
			subtitles: "[00:00.50] Waiting".to_string(),
			..Default::default()
		};
		let contributors = vec![
			TrackContributor {
				name: "Anthony Gonzalez".to_string(),
				role: "Composer".to_string(),
			},
			TrackContributor {
				name: "Yann Gonzalez".to_string(),
				role: "Lyricist".to_string(),
			},
			TrackContributor {
				name: "Justin Meldal-Johnsen".to_string(),
				role: "Producer".to_string(),
			},
			TrackContributor {
				name: "Tony Hoffer".to_string(),
				role: "Mixing Engineer".to_string(),
			},
			TrackContributor {
				name: "Mike Marsh".to_string(),
				role: "Mastering Engineer".to_string(),
			},
			TrackContributor {
				name: "Joseph Trapanese".to_string(),
				role: "Conductor".to_string(),
			},
			TrackContributor {
				name: "Morgan Kibby".to_string(),
				role: "Vocals".to_string(),
			},
			TrackContributor {
				name: "Naïve".to_string(),
				role: "Record Label".to_string(),
			},
		];

		TrackMetadata::from_track_and_album(
			&track,
			&album,
			&info,
			Some(Bytes::from_static(b"\xff\xd8\xff\xe0cover")),
		)
		.with_vendor("custom-mp4")
		.with_tag("CUSTOM_KEY", "custom_val")
		.with_lyrics(&lyrics)
		.with_contributors(&contributors)
	}

	fn assert_mp4_tags_match(tagged: &[u8]) {
		let tag = mp4ameta::Tag::read_from(&mut Cursor::new(tagged)).unwrap();
		assert_eq!(tag.title(), Some("Midnight City (Single Edit)"));
		assert_eq!(tag.artists().collect::<Vec<_>>(), vec!["M83", "Guest"]);
		assert_eq!(tag.album(), Some("Hurry Up"));
		assert_eq!(tag.album_artists().collect::<Vec<_>>(), vec!["M83"]);
		assert_eq!(
			tag.composers().collect::<Vec<_>>(),
			vec!["Anthony Gonzalez"]
		);
		assert_eq!(tag.lyricists().collect::<Vec<_>>(), vec!["Yann Gonzalez"]);
		assert_eq!(tag.label(), Some("Naïve"));
		assert_eq!(tag.track(), (Some(2), Some(15)));
		assert_eq!(tag.disc(), (Some(1), Some(2)));
		assert_eq!(tag.year(), Some("2011-10-18"));
		assert_eq!(tag.isrc(), Some("FR1234567890"));
		assert_eq!(tag.copyright(), Some("(P) 2024 Label"));
		assert_eq!(tag.bpm(), Some(105));
		assert_eq!(tag.advisory_rating(), Some(AdvisoryRating::Explicit));
		assert_eq!(tag.encoder(), Some("custom-mp4"));
		assert_eq!(tag.lyrics(), Some("[00:00.50] Waiting"));
		let artwork = tag.artwork().unwrap();
		assert_eq!(artwork.fmt, mp4ameta::ImgFmt::Jpeg);
		assert_eq!(artwork.data, b"\xff\xd8\xff\xe0cover");

		for (name, expected) in [
			("PRODUCER", "Justin Meldal-Johnsen"),
			("MIXER", "Tony Hoffer"),
			("ENGINEER", "Mike Marsh"),
			("CONDUCTOR", "Joseph Trapanese"),
			("PERFORMER", "Morgan Kibby (Vocals)"),
			("BARCODE", "886443000000"),
			("RELEASETYPE", "ALBUM"),
			("URL", "https://tidal.com/track/42"),
			("REPLAYGAIN_TRACK_GAIN", "-7.50 dB"),
			("REPLAYGAIN_TRACK_PEAK", "0.950000"),
			("REPLAYGAIN_ALBUM_GAIN", "-6.25 dB"),
			("REPLAYGAIN_ALBUM_PEAK", "0.990000"),
			("CUSTOM_KEY", "custom_val"),
		] {
			let ident = mp4ameta::FreeformIdent::new_static("com.apple.iTunes", name);
			assert_eq!(tag.strings_of(&ident).next(), Some(expected));
		}
	}

	#[test]
	fn test_mp4_tag_bytes_preserves_mdat() {
		let mdat_payload = b"AAC_AUDIO_FRAMES_1234567890";
		let raw = build_minimal_m4a(mdat_payload);
		let meta = sample_metadata();

		let tagged = tag_bytes_auto(Bytes::from(raw), &meta).unwrap();
		assert_mp4_tags_match(&tagged);
		assert!(
			tagged
				.windows(mdat_payload.len())
				.any(|w| w == mdat_payload)
		);

		let fmp4_raw = build_minimal_fmp4(mdat_payload);
		let fmp4_tagged = tag_bytes(Bytes::from(fmp4_raw), &meta).unwrap();
		assert_mp4_tags_match(&fmp4_tagged);
		assert!(
			fmp4_tagged
				.windows(mdat_payload.len())
				.any(|w| w == mdat_payload)
		);
	}

	#[test]
	fn test_mp4_tag_file() {
		let mut path = std::env::temp_dir();
		path.push(format!(
			"tss_tidal_mp4_test_{}_{}.m4a",
			std::process::id(),
			std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.unwrap()
				.as_nanos()
		));
		let mdat_payload = b"AAC_FILE_PAYLOAD";
		std::fs::write(&path, build_minimal_m4a(mdat_payload)).unwrap();

		let mut meta = sample_metadata();
		meta.cover_art = Some(Bytes::from_static(b"\x89PNG\r\n\x1a\npngdata"));
		tag_file(&path, &meta).unwrap();

		let written = std::fs::read(&path).unwrap();
		let _ = std::fs::remove_file(&path);

		let tag = mp4ameta::Tag::read_from(&mut Cursor::new(&written)).unwrap();
		assert_eq!(tag.title(), Some("Midnight City (Single Edit)"));
		assert_eq!(tag.artwork().unwrap().fmt, mp4ameta::ImgFmt::Png);
		assert!(
			written
				.windows(mdat_payload.len())
				.any(|w| w == mdat_payload)
		);
	}

	fn build_mdat_before_moov_m4a(mdat_payload: &[u8]) -> Vec<u8> {
		let ftyp = mp4_box(b"ftyp", b"M4A \0\0\0\0M4A mp42isom");
		let mdat = mp4_box(b"mdat", mdat_payload);
		let mdat_data_offset = (ftyp.len() + 8) as u32;

		let mut mvhd_body = vec![0u8; 96];
		mvhd_body[8..12].copy_from_slice(&44_100u32.to_be_bytes());
		mvhd_body[12..16].copy_from_slice(&44_100u32.to_be_bytes());
		let mvhd = full_box(b"mvhd", &mvhd_body);

		let mut mdhd_body = vec![0u8; 20];
		mdhd_body[8..12].copy_from_slice(&44_100u32.to_be_bytes());
		mdhd_body[12..16].copy_from_slice(&44_100u32.to_be_bytes());
		let mdhd = full_box(b"mdhd", &mdhd_body);

		let mut hdlr_body = vec![0u8; 21];
		hdlr_body[4..8].copy_from_slice(b"soun");
		let hdlr = full_box(b"hdlr", &hdlr_body);

		let stsd = full_box(b"stsd", &[0u8; 4]);
		let stts = full_box(b"stts", &[0u8; 4]);
		let stsc = full_box(b"stsc", &[0u8; 4]);
		let stsz = full_box(b"stsz", &[0u8; 8]);
		let stco = full_box(
			b"stco",
			&[&1u32.to_be_bytes()[..], &mdat_data_offset.to_be_bytes()[..]].concat(),
		);

		let mut tkhd_body = vec![0u8; 80];
		tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes());
		let tkhd = full_box(b"tkhd", &tkhd_body);

		let stbl = mp4_box(b"stbl", &[stsd, stts, stsc, stsz, stco].concat());
		let minf = mp4_box(b"minf", &stbl);
		let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
		let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
		let moov = mp4_box(b"moov", &[mvhd, trak].concat());
		[ftyp, mdat, moov].concat()
	}

	#[test]
	fn test_mp4_fast_start_prefix_tagging_matches_mp4ameta_byte_for_byte() {
		let mdat_payload = b"AAC_AUDIO_FRAMES_BYTE_EXACT_PARITY_TEST_0123456789";
		let meta = sample_metadata();
		let userdata = build_mp4_userdata(&meta);

		for raw in [
			build_minimal_m4a(mdat_payload),
			build_minimal_fmp4(mdat_payload),
		] {
			let mut expected_cursor = Cursor::new(raw.clone());
			userdata
				.write_with(&mut expected_cursor, &MP4_WRITE_CONFIG)
				.unwrap();
			let expected = expected_cursor.into_inner();

			let via_bytes = tag_bytes(Bytes::from(raw.clone()), &meta).unwrap();
			assert_eq!(via_bytes.as_ref(), expected.as_slice());

			let via_vec = tag_vec(raw.clone(), &meta).unwrap();
			assert_eq!(via_vec, expected);

			let raw_bytes = Bytes::from(raw);
			let raw_start = raw_bytes.as_ptr() as usize;
			let raw_end = raw_start + raw_bytes.len();
			let Mp4PrefixLayout::MoovReady { moov_end } = inspect_mp4_prefix(&raw_bytes) else {
				panic!("expected fast-start moov layout");
			};
			let (head, tail, delta) = split_mp4_prefix(raw_bytes.clone(), moov_end, &meta).unwrap();
			let tail = tail.expect("expected zero-copy mdat tail");
			let tail_ptr = tail.as_ptr() as usize;
			assert!(tail_ptr >= raw_start && tail_ptr < raw_end);
			assert_eq!(delta, expected.len() as i64 - raw_bytes.len() as i64);
			assert_eq!([head.as_ref(), tail.as_ref()].concat(), expected);
		}
	}

	#[test]
	fn test_mp4_mdat_before_moov_and_empty_metadata_zero_copy() {
		let mdat_payload = b"NON_FAST_START_AUDIO_DATA";
		let raw = Bytes::from(build_mdat_before_moov_m4a(mdat_payload));
		assert_eq!(inspect_mp4_prefix(&raw), Mp4PrefixLayout::MdatBeforeMoov);

		let untouched = tag_bytes(raw.clone(), &TrackMetadata::default()).unwrap();
		assert_eq!(untouched.as_ptr(), raw.as_ptr());

		let meta = sample_metadata();
		let tagged = tag_bytes(raw, &meta).unwrap();
		assert_mp4_tags_match(&tagged);
		assert!(
			tagged
				.windows(mdat_payload.len())
				.any(|w| w == mdat_payload)
		);
	}

	#[test]
	fn test_mp4_inspect_chunks_across_split_boundaries() {
		let mdat_payload = b"SPLIT_CHUNK_BOUNDARY_PAYLOAD";
		let raw = build_minimal_m4a(mdat_payload);
		let Mp4PrefixLayout::MoovReady {
			moov_end: expected_moov_end,
		} = inspect_mp4_prefix(&raw)
		else {
			panic!("expected MoovReady");
		};

		let mut chunks = Vec::new();
		let mut total = 0usize;
		let mut found_end = None;
		for piece in raw.chunks(19) {
			chunks.push(Bytes::copy_from_slice(piece));
			total += piece.len();
			match inspect_chunks_mp4_prefix(&chunks, total) {
				Mp4PrefixLayout::MoovReady { moov_end } => {
					found_end = Some(moov_end);
					break;
				}
				Mp4PrefixLayout::NeedMoreBytes => {}
				other => panic!("unexpected layout: {other:?}"),
			}
		}
		assert_eq!(found_end, Some(expected_moov_end));

		let (prefix, tail_chunks) = split_chunks_at(chunks, expected_moov_end);
		assert_eq!(prefix, &raw[..expected_moov_end]);
		let mut reassembled = prefix;
		for tail in tail_chunks {
			reassembled.extend_from_slice(&tail);
		}
		assert_eq!(reassembled, &raw[..total]);
	}

	#[test]
	fn test_mp4_tag_file_mdat_before_moov() {
		let mut path = std::env::temp_dir();
		path.push(format!(
			"tss_tidal_mp4_nonfast_test_{}_{}.m4a",
			std::process::id(),
			std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.unwrap()
				.as_nanos()
		));
		let mdat_payload = b"NON_FAST_START_FILE_PAYLOAD";
		std::fs::write(&path, build_mdat_before_moov_m4a(mdat_payload)).unwrap();

		tag_file(&path, &sample_metadata()).unwrap();
		let written = std::fs::read(&path).unwrap();
		let _ = std::fs::remove_file(&path);

		assert_mp4_tags_match(&written);
		assert!(
			written
				.windows(mdat_payload.len())
				.any(|w| w == mdat_payload)
		);
	}
}
