use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::stream::{Stream, StreamExt};

use super::manifest::FlacRemux;
use super::tagging::{TrackMetadata, split_flac_metadata};
use super::upstream::{ChunkError, MediaByteStream};

const REMUX_BUF_SHRINK_THRESHOLD: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid FLAC-in-MP4 segment")]
pub struct RemuxError;

fn parse_box_header(data: &[u8]) -> Result<Option<([u8; 4], usize, usize)>, RemuxError> {
	if data.len() < 8 {
		return Ok(None);
	}
	let size32 = u32::from_be_bytes(data[0..4].try_into().map_err(|_| RemuxError)?);
	let fourcc: [u8; 4] = data[4..8].try_into().map_err(|_| RemuxError)?;
	let (box_len, hdr_len) = match size32 {
		1 => {
			if data.len() < 16 {
				return Ok(None);
			}
			let ext = u64::from_be_bytes(data[8..16].try_into().map_err(|_| RemuxError)?);
			(usize::try_from(ext).map_err(|_| RemuxError)?, 16usize)
		}
		0 => return Err(RemuxError),
		n => (n as usize, 8usize),
	};
	if box_len < hdr_len {
		return Err(RemuxError);
	}
	if box_len > data.len() {
		return Ok(None);
	}
	Ok(Some((fourcc, hdr_len, box_len)))
}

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

	fn build_flac_header(
		moov_payload: &[u8],
		duration: Option<FlacRemux>,
	) -> Result<Vec<u8>, RemuxError> {
		let dfla = find_dfla(moov_payload).ok_or(RemuxError)?;
		let mut out = Vec::with_capacity(4 + dfla.len());
		out.extend_from_slice(b"fLaC");
		out.extend_from_slice(dfla);
		if let Some(remux) = duration {
			patch_total_samples(&mut out[4..], remux);
		}
		Ok(out)
	}

	pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, RemuxError> {
		let mut out = Vec::new();
		if self.buf.is_empty() {
			let mut pos = 0usize;
			while let Some((fourcc, hdr_len, box_len)) = parse_box_header(&chunk[pos..])? {
				let payload = &chunk[pos + hdr_len..pos + box_len];
				match &fourcc {
					b"moov" if !self.wrote_header => {
						out.extend_from_slice(&Self::build_flac_header(payload, self.duration)?);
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
			if pos < chunk.len() {
				self.buf.extend_from_slice(&chunk[pos..]);
			}
			return Ok(out);
		}

		self.buf.extend_from_slice(chunk);
		let mut pos = 0usize;

		while let Some((fourcc, hdr_len, box_len)) = parse_box_header(&self.buf[pos..])? {
			let payload = &self.buf[pos + hdr_len..pos + box_len];
			match &fourcc {
				b"moov" if !self.wrote_header => {
					out.extend_from_slice(&Self::build_flac_header(payload, self.duration)?);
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

		if pos == self.buf.len() {
			self.buf.clear();
			if self.buf.capacity() > REMUX_BUF_SHRINK_THRESHOLD {
				self.buf.shrink_to(0);
			}
		} else if pos > 0 {
			self.buf.drain(..pos);
		}
		Ok(out)
	}

	pub fn push_bytes(&mut self, chunk: Bytes) -> Result<Vec<Bytes>, RemuxError> {
		if !self.buf.is_empty() {
			let out = self.push(&chunk)?;
			return Ok(if out.is_empty() {
				Vec::new()
			} else {
				vec![Bytes::from(out)]
			});
		}

		let mut out = Vec::new();
		let mut pos = 0usize;

		while let Some((fourcc, hdr_len, box_len)) = parse_box_header(&chunk[pos..])? {
			match &fourcc {
				b"moov" if !self.wrote_header => {
					let header = Self::build_flac_header(
						&chunk[pos + hdr_len..pos + box_len],
						self.duration,
					)?;
					self.wrote_header = true;
					out.push(Bytes::from(header));
				}
				b"mdat" => {
					if !self.wrote_header {
						return Err(RemuxError);
					}
					out.push(chunk.slice(pos + hdr_len..pos + box_len));
				}
				_ => {}
			}
			pos += box_len;
		}

		if pos < chunk.len() {
			self.buf.extend_from_slice(&chunk[pos..]);
		}
		Ok(out)
	}

	fn push_bytes_into(
		&mut self,
		chunk: Bytes,
		out: &mut VecDeque<Bytes>,
	) -> Result<(), RemuxError> {
		if !self.buf.is_empty() {
			let bytes = self.push(&chunk)?;
			if !bytes.is_empty() {
				out.push_back(Bytes::from(bytes));
			}
			return Ok(());
		}

		let mut pos = 0usize;
		while let Some((fourcc, hdr_len, box_len)) = parse_box_header(&chunk[pos..])? {
			match &fourcc {
				b"moov" if !self.wrote_header => {
					let header = Self::build_flac_header(
						&chunk[pos + hdr_len..pos + box_len],
						self.duration,
					)?;
					self.wrote_header = true;
					if !header.is_empty() {
						out.push_back(Bytes::from(header));
					}
				}
				b"mdat" => {
					if !self.wrote_header {
						return Err(RemuxError);
					}
					let slice = chunk.slice(pos + hdr_len..pos + box_len);
					if !slice.is_empty() {
						out.push_back(slice);
					}
				}
				_ => {}
			}
			pos += box_len;
		}

		if pos < chunk.len() {
			self.buf.extend_from_slice(&chunk[pos..]);
		}
		Ok(())
	}
}

struct Fmp4FlacStream {
	source: MediaByteStream,
	remuxer: Fmp4ToFlacRemuxer,
	pending: VecDeque<Bytes>,
	done: bool,
}

impl Stream for Fmp4FlacStream {
	type Item = Result<Bytes, ChunkError>;

	fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let this = self.as_mut().get_mut();
		loop {
			if let Some(bytes) = this.pending.pop_front() {
				return Poll::Ready(Some(Ok(bytes)));
			}
			if this.done {
				return Poll::Ready(None);
			}
			match this.source.as_mut().poll_next(cx) {
				Poll::Ready(Some(Ok(chunk))) => {
					if let Err(err) = this.remuxer.push_bytes_into(chunk, &mut this.pending) {
						this.done = true;
						return Poll::Ready(Some(Err(ChunkError::Network(err.to_string()))));
					}
				}
				Poll::Ready(Some(Err(err))) => {
					this.done = true;
					return Poll::Ready(Some(Err(err)));
				}
				Poll::Ready(None) => {
					this.done = true;
					return Poll::Ready(None);
				}
				Poll::Pending => return Poll::Pending,
			}
		}
	}
}

pub async fn remux_mp4_to_flac(
	mut source: MediaByteStream,
	remux: FlacRemux,
	metadata: Option<&TrackMetadata>,
) -> Result<MediaByteStream, ChunkError> {
	let mut remuxer = Fmp4ToFlacRemuxer::new(Some(remux));
	let mut pending = VecDeque::with_capacity(2);

	while pending.is_empty() {
		let Some(chunk) = source.next().await else {
			return Err(ChunkError::Network("empty DASH stream".to_string()));
		};
		remuxer
			.push_bytes_into(chunk?, &mut pending)
			.map_err(|err| ChunkError::Network(err.to_string()))?;
	}

	if let Some(meta) = metadata.filter(|m| !m.is_empty())
		&& let Some(first) = pending.pop_front()
	{
		let (head, tail, _) = split_flac_metadata(first, meta);
		if let Some(tail) = tail
			&& !tail.is_empty()
		{
			pending.push_front(tail);
		}
		if !head.is_empty() {
			pending.push_front(head);
		}
	}

	Ok(Box::pin(Fmp4FlacStream {
		source,
		remuxer,
		pending,
		done: false,
	}))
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
	use futures_util::stream::{self, TryStreamExt};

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
		let metadata = TrackMetadata::default().with_tag("TITLE", "Song");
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

	#[test]
	fn test_push_bytes_zero_copy_mdat() {
		let blocks = streaminfo_blocks(0);
		let init = Bytes::from(fmp4_init(&blocks));
		let segment = Bytes::from(fmp4_segment());
		let seg_start = segment.as_ptr() as usize;
		let seg_end = seg_start + segment.len();

		let mut remuxer = Fmp4ToFlacRemuxer::default();
		let init_out = remuxer.push_bytes(init).unwrap();
		assert_eq!(init_out.len(), 1);
		assert_eq!(init_out[0].as_ref(), [&b"fLaC"[..], &blocks[..]].concat());

		let seg_out = remuxer.push_bytes(segment).unwrap();
		assert_eq!(seg_out.len(), 1);
		let mdat_ptr = seg_out[0].as_ptr() as usize;
		assert!(mdat_ptr >= seg_start && mdat_ptr < seg_end);
		assert_eq!(seg_out[0].as_ref(), b"FRAMES");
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
