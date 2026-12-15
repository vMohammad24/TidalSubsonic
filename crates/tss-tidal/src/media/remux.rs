use bytes::Bytes;
use futures_util::stream::{StreamExt, TryStreamExt};

use super::dash::prime_stream;
use super::flac::{FlacMetadata, embed_flac_metadata};
use super::manifest::FlacRemux;
use super::upstream::{ChunkError, MediaByteStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid FLAC-in-MP4 segment")]
pub struct RemuxError;

#[derive(Default)]
pub struct Fmp4ToFlacRemuxer {
	buf: Vec<u8>,
	wrote_header: bool,
	duration: Option<FlacRemux>,
}

impl Fmp4ToFlacRemuxer {
	pub fn new(duration: Option<FlacRemux>) -> Self {
		Self {
			duration,
			..Default::default()
		}
	}

	pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, RemuxError> {
		self.buf.extend_from_slice(chunk);
		let mut out = Vec::new();
		let mut pos = 0usize;

		while pos + 8 <= self.buf.len() {
			let size32 =
				u32::from_be_bytes(self.buf[pos..pos + 4].try_into().map_err(|_| RemuxError)?);
			let fourcc: [u8; 4] = self.buf[pos + 4..pos + 8]
				.try_into()
				.map_err(|_| RemuxError)?;
			let (box_len, hdr_len) = match size32 {
				1 => {
					if pos + 16 > self.buf.len() {
						break;
					}
					let ext = u64::from_be_bytes(
						self.buf[pos + 8..pos + 16]
							.try_into()
							.map_err(|_| RemuxError)?,
					);
					(usize::try_from(ext).map_err(|_| RemuxError)?, 16usize)
				}
				0 => return Err(RemuxError),
				n => (n as usize, 8usize),
			};
			if box_len < hdr_len {
				return Err(RemuxError);
			}
			if box_len > self.buf.len() - pos {
				break;
			}

			let payload = &self.buf[pos + hdr_len..pos + box_len];
			match &fourcc {
				b"moov" if !self.wrote_header => {
					let mut blocks = find_dfla(payload).ok_or(RemuxError)?.to_vec();
					if let Some(remux) = self.duration {
						patch_total_samples(&mut blocks, remux);
					}
					out.extend_from_slice(b"fLaC");
					out.extend_from_slice(&blocks);
					self.wrote_header = true;
				}
				b"mdat" => {
					if !self.wrote_header {
						return Err(RemuxError);
					}
					out.extend_from_slice(payload);
				}
				_ => {}
			}
			pos += box_len;
		}

		self.buf.drain(..pos);
		Ok(out)
	}
}

pub async fn remux_mp4_to_flac(
	source: MediaByteStream,
	remux: FlacRemux,
	flac_metadata: Option<&FlacMetadata>,
) -> Result<MediaByteStream, ChunkError> {
	let mut remuxer = Fmp4ToFlacRemuxer::new(Some(remux));
	let metadata = flac_metadata.cloned();
	let mut tagged = false;
	let remuxed: MediaByteStream = Box::pin(
		source
			.map(move |chunk| {
				let out = remuxer
					.push(&chunk?)
					.map_err(|err| ChunkError::Network(err.to_string()))?;
				let bytes = Bytes::from(out);
				match (&metadata, tagged || bytes.is_empty()) {
					(Some(meta), false) => {
						tagged = true;
						Ok(embed_flac_metadata(bytes, meta).0)
					}
					_ => Ok(bytes),
				}
			})
			.try_filter(|bytes| std::future::ready(!bytes.is_empty())),
	);
	prime_stream(remuxed).await
}

fn patch_total_samples(blocks: &mut [u8], remux: FlacRemux) {
	const TOTAL_MASK: u64 = 0xf_ffff_ffff;
	if blocks.first().is_none_or(|header| header & 0x7f != 0) {
		return;
	}
	let Some(info) = blocks.get_mut(4..38) else {
		return;
	};
	let Ok(packed) = <[u8; 8]>::try_from(&info[10..18]) else {
		return;
	};
	let packed = u64::from_be_bytes(packed);
	let rate = u128::from(packed >> 44);
	if remux.timescale == 0 || packed & TOTAL_MASK != 0 {
		return;
	}
	let total = u128::from(remux.ticks) * rate / u128::from(remux.timescale);
	let Ok(total) = u64::try_from(total) else {
		return;
	};
	if total > TOTAL_MASK {
		return;
	}
	info[10..18].copy_from_slice(&(packed | total).to_be_bytes());
}

fn iter_boxes(mut data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
	std::iter::from_fn(move || {
		let size = u32::from_be_bytes(data.get(0..4)?.try_into().ok()?) as usize;
		let fourcc: [u8; 4] = data.get(4..8)?.try_into().ok()?;
		if size < 8 || size > data.len() {
			return None;
		}
		let payload = &data[8..size];
		data = &data[size..];
		Some((fourcc, payload))
	})
}

fn find_dfla(data: &[u8]) -> Option<&[u8]> {
	iter_boxes(data).find_map(|(fourcc, payload)| match &fourcc {
		b"trak" | b"mdia" | b"minf" | b"stbl" => find_dfla(payload),
		b"stsd" => find_dfla(payload.get(8..)?),
		b"fLaC" => find_dfla(payload.get(28..)?),
		b"dfLa" => payload.get(4..).filter(|blocks| blocks.len() >= 4 + 34),
		_ => None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures_util::stream;

	fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
		let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
		out.extend_from_slice(fourcc);
		out.extend_from_slice(payload);
		out
	}

	fn streaminfo_blocks(total_samples: u64) -> Vec<u8> {
		let packed = (96_000u64 << 44) | (1 << 41) | (23 << 36) | total_samples;
		let mut body = [0u8; 34];
		body[10..18].copy_from_slice(&packed.to_be_bytes());
		[&[0x80u8, 0, 0, 34][..], &body[..]].concat()
	}

	fn fmp4_init(blocks: &[u8]) -> Vec<u8> {
		let dfla = mp4_box(b"dfLa", &[&[0u8; 4][..], blocks].concat());
		let flac_entry = mp4_box(b"fLaC", &[&[0u8; 28][..], &dfla[..]].concat());
		let stsd = mp4_box(b"stsd", &[&[0u8; 8][..], &flac_entry[..]].concat());
		let moov = ["stbl", "minf", "mdia", "trak", "moov"]
			.iter()
			.fold(stsd, |inner, name| {
				mp4_box(name.as_bytes().try_into().unwrap(), &inner)
			});
		[mp4_box(b"ftyp", b"iso5\0\0\0\0"), moov].concat()
	}

	fn fmp4_segment() -> Vec<u8> {
		[mp4_box(b"moof", b"xxxx"), mp4_box(b"mdat", b"FRAMES")].concat()
	}

	#[test]
	fn test_fmp4_flac_remux_across_chunk_boundaries() {
		let blocks = streaminfo_blocks(0);
		let init = fmp4_init(&blocks);
		let segment = fmp4_segment();

		let mut remuxer = Fmp4ToFlacRemuxer::default();
		let mut out = Vec::new();
		for chunk in [&init[..], &segment[..]] {
			for piece in chunk.chunks(5) {
				out.extend(remuxer.push(piece).unwrap());
			}
		}
		assert_eq!(out, [&b"fLaC"[..], &blocks[..], b"FRAMES"].concat());
		assert!(
			Fmp4ToFlacRemuxer::default()
				.push(&mp4_box(b"mdat", b"x"))
				.is_err()
		);
	}

	#[test]
	fn test_fmp4_flac_remux_rejects_malformed_boxes() {
		assert!(
			Fmp4ToFlacRemuxer::default()
				.push(&[0, 0, 0, 0, b'm', b'd', b'a', b't'])
				.is_err()
		);
		let huge = [&[0, 0, 0, 1][..], b"mdat", &[0xff; 8][..]].concat();
		assert!(Fmp4ToFlacRemuxer::default().push(&huge).unwrap().is_empty());
		let short_dfla = fmp4_init(&[0x80, 0, 0, 34]);
		assert!(Fmp4ToFlacRemuxer::default().push(&short_dfla).is_err());
	}

	#[tokio::test]
	async fn test_remux_mp4_to_flac_tags_and_patches_total_samples() {
		let init = fmp4_init(&streaminfo_blocks(0));
		let source: MediaByteStream = Box::pin(stream::iter(
			[init, fmp4_segment()]
				.into_iter()
				.map(|bytes| Ok(Bytes::from(bytes))),
		));
		let metadata = FlacMetadata::default().with_tag("TITLE", "Song");
		let remux = FlacRemux {
			ticks: 192_000,
			timescale: 96_000,
		};
		let out: Vec<u8> = remux_mp4_to_flac(source, remux, Some(&metadata))
			.await
			.unwrap()
			.try_collect::<Vec<_>>()
			.await
			.unwrap()
			.concat();
		assert!(out.starts_with(b"fLaC"));
		assert!(out.ends_with(b"FRAMES"));
		assert!(out.windows(10).any(|w| w == b"TITLE=Song"));
		let packed = u64::from_be_bytes(out[18..26].try_into().unwrap());
		assert_eq!(packed & 0xf_ffff_ffff, 192_000);
		assert_eq!(packed >> 44, 96_000);
	}

	#[tokio::test]
	async fn test_remux_mp4_to_flac_fails_before_streaming_on_bad_init() {
		let source: MediaByteStream =
			Box::pin(stream::iter([Ok(Bytes::from(mp4_box(b"moov", b"")))]));
		let remux = FlacRemux {
			ticks: 0,
			timescale: 0,
		};
		assert!(remux_mp4_to_flac(source, remux, None).await.is_err());
	}
}
