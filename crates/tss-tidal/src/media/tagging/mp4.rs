use std::io::Cursor;
use std::path::Path;

use bytes::Bytes;
use mp4ameta::{AdvisoryRating, Data, DataIdent, Img, Userdata, WriteConfig};

use super::{TagError, TrackMetadata};

const MP4_WRITE_CONFIG: WriteConfig = WriteConfig {
	write_meta_items: true,
	write_chapter_list: false,
	write_chapter_track: false,
	..WriteConfig::NONE
};

pub fn tag_vec(buf: Vec<u8>, metadata: &TrackMetadata) -> Result<Vec<u8>, (Vec<u8>, TagError)> {
	if metadata.is_empty() {
		return Ok(buf);
	}
	let userdata = build_mp4_userdata(metadata);
	let mut cursor = Cursor::new(buf);
	match userdata.write_with(&mut cursor, &MP4_WRITE_CONFIG) {
		Ok(()) => Ok(cursor.into_inner()),
		Err(err) => Err((cursor.into_inner(), TagError::Mp4(err))),
	}
}

pub fn tag_bytes(data: Bytes, metadata: &TrackMetadata) -> Result<Bytes, TagError> {
	tag_vec(Vec::from(data), metadata)
		.map(Bytes::from)
		.map_err(|(_, err)| err)
}

pub fn tag_file(path: &Path, metadata: &TrackMetadata) -> Result<(), TagError> {
	if metadata.is_empty() {
		return Ok(());
	}
	let userdata = build_mp4_userdata(metadata);
	userdata.write_with_path(path, &MP4_WRITE_CONFIG)?;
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
}
