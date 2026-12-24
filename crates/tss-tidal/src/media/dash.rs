use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use futures_util::stream::{self, Stream, StreamExt};
use quick_xml::Reader;
use quick_xml::events::Event;

use super::gate::MediaGuard;
use super::manifest::FlacRemux;
use super::remux::remux_mp4_to_flac;
use super::tagging::mp4::{self, Mp4PrefixLayout};
use super::tagging::{AudioFormat, TrackMetadata};
use super::upstream::{
	ChunkError, ChunkFetchConfig, MAX_IN_MEMORY_MP4_TAG_BYTES, MediaByteStream, STREAM_CONCURRENCY,
	fetch_upstream_hedged_bytes,
};

const INLINE_MP4_PREFIX_TAG_THRESHOLD: usize = 256 * 1024;

pub struct DashManifest {
	pub mime_type: String,
	pub codecs: String,
	pub total_ticks: u64,
	pub timescale: u64,
	pub urls: Vec<String>,
}

pub struct DashManifestParser;

impl DashManifestParser {
	pub fn parse(xml: &str) -> Result<DashManifest, String> {
		parse_dash_manifest(xml)
	}
}

static DEFAULT_DASH_CONCURRENCY: AtomicUsize = AtomicUsize::new(STREAM_CONCURRENCY);

pub fn set_default_dash_concurrency(concurrency: usize) {
	DEFAULT_DASH_CONCURRENCY.store(concurrency.max(1), Ordering::Relaxed);
}

pub fn default_dash_concurrency() -> usize {
	DEFAULT_DASH_CONCURRENCY.load(Ordering::Relaxed).max(1)
}

pub async fn open_dash_stream(
	urls: Vec<String>,
	client: reqwest::Client,
	config: ChunkFetchConfig,
	remux_flac: Option<FlacRemux>,
	metadata: Option<&TrackMetadata>,
) -> Result<MediaByteStream, ChunkError> {
	open_dash_stream_with_concurrency(
		urls,
		client,
		default_dash_concurrency(),
		config,
		remux_flac,
		metadata,
	)
	.await
}

pub async fn open_dash_stream_with_concurrency(
	urls: Vec<String>,
	client: reqwest::Client,
	concurrency: usize,
	config: ChunkFetchConfig,
	remux_flac: Option<FlacRemux>,
	metadata: Option<&TrackMetadata>,
) -> Result<MediaByteStream, ChunkError> {
	open_dash_inner(
		urls,
		client,
		concurrency,
		config,
		remux_flac,
		metadata,
		MediaGuard::default(),
	)
	.await
}

pub(super) async fn open_dash_inner(
	urls: Vec<String>,
	client: reqwest::Client,
	concurrency: usize,
	config: ChunkFetchConfig,
	remux_flac: Option<FlacRemux>,
	metadata: Option<&TrackMetadata>,
	guard: MediaGuard,
) -> Result<MediaByteStream, ChunkError> {
	let mut stream: MediaByteStream = Box::pin(build_dash_inner(
		urls,
		client,
		concurrency.max(1),
		config,
		guard,
	));
	match remux_flac {
		Some(remux) => remux_mp4_to_flac(stream, remux, metadata).await,
		None => {
			let first = stream
				.next()
				.await
				.unwrap_or_else(|| Err(ChunkError::Network("empty DASH stream".to_string())))?;
			let Some(meta) = metadata.filter(|m| !m.is_empty()) else {
				return Ok(Box::pin(
					stream::once(std::future::ready(Ok(first))).chain(stream),
				));
			};
			if AudioFormat::from_bytes(&first) != Some(AudioFormat::Mp4) {
				return Ok(Box::pin(
					stream::once(std::future::ready(Ok(first))).chain(stream),
				));
			}

			tag_dash_mp4_stream(first, stream, meta).await
		}
	}
}

async fn tag_dash_mp4_stream(
	first: Bytes,
	mut rest: MediaByteStream,
	meta: &TrackMetadata,
) -> Result<MediaByteStream, ChunkError> {
	match mp4::inspect_mp4_prefix(&first) {
		Mp4PrefixLayout::MoovReady { moov_end } => {
			let result = if moov_end > INLINE_MP4_PREFIX_TAG_THRESHOLD {
				let prefix = first.slice(..moov_end);
				let userdata = mp4::build_mp4_userdata(meta);
				let extra_hint = mp4::estimated_tag_overhead(meta);
				match tokio::task::spawn_blocking(move || {
					mp4::tag_moov_prefix_with_userdata(&prefix, &userdata, extra_hint)
				})
				.await
				{
					Ok(Ok(tagged)) => {
						let tail = (moov_end < first.len()).then(|| first.slice(moov_end..));
						Ok((Bytes::from(tagged), tail))
					}
					Ok(Err(err)) => Err((first, err.to_string())),
					Err(err) => Err((first, err.to_string())),
				}
			} else {
				mp4::split_mp4_prefix(first, moov_end, meta)
					.map(|(head, tail, _)| (head, tail))
					.map_err(|(raw, err)| (raw, err.to_string()))
			};

			return match result {
				Ok((head, tail)) => {
					let pieces = [Some(head), tail];
					Ok(Box::pin(
						stream::iter(pieces.into_iter().flatten().map(Ok)).chain(rest),
					))
				}
				Err((raw, err)) => {
					tracing::warn!(error = %err, "Failed to tag DASH M4A download; serving untagged");
					Ok(Box::pin(
						stream::once(std::future::ready(Ok(raw))).chain(rest),
					))
				}
			};
		}
		Mp4PrefixLayout::Unsupported => {
			return Ok(Box::pin(
				stream::once(std::future::ready(Ok(first))).chain(rest),
			));
		}
		Mp4PrefixLayout::NeedMoreBytes | Mp4PrefixLayout::MdatBeforeMoov => {}
	}

	let mut total_len = first.len();
	let mut chunks = vec![first];
	if total_len as u64 > MAX_IN_MEMORY_MP4_TAG_BYTES {
		return Ok(Box::pin(
			stream::iter(chunks.into_iter().map(Ok)).chain(rest),
		));
	}

	let mut layout = mp4::inspect_chunks_mp4_prefix(&chunks, total_len);
	while let Some(chunk) = rest.next().await {
		let chunk = chunk?;
		let next_len = total_len.saturating_add(chunk.len());
		chunks.push(chunk);
		total_len = next_len;

		if matches!(layout, Mp4PrefixLayout::NeedMoreBytes) {
			layout = mp4::inspect_chunks_mp4_prefix(&chunks, total_len);
			if let Mp4PrefixLayout::MoovReady { moov_end } = layout
				&& moov_end as u64 <= MAX_IN_MEMORY_MP4_TAG_BYTES
			{
				let (prefix, tail_chunks) = mp4::split_chunks_at(chunks, moov_end);
				let userdata = mp4::build_mp4_userdata(meta);
				let extra_hint = mp4::estimated_tag_overhead(meta);
				let tagged = if moov_end > INLINE_MP4_PREFIX_TAG_THRESHOLD {
					match tokio::task::spawn_blocking(move || {
						mp4::tag_moov_prefix_with_userdata(&prefix, &userdata, extra_hint)
							.map_err(|err| (prefix, err.to_string()))
					})
					.await
					{
						Ok(res) => res,
						Err(err) => {
							return Err(ChunkError::Network(format!(
								"MP4 tagging task failed: {err}"
							)));
						}
					}
				} else {
					mp4::tag_moov_prefix_with_userdata(&prefix, &userdata, extra_hint)
						.map_err(|err| (prefix, err.to_string()))
				};
				return match tagged {
					Ok(head) => Ok(Box::pin(
						stream::once(std::future::ready(Ok(Bytes::from(head))))
							.chain(stream::iter(tail_chunks.into_iter().map(Ok)))
							.chain(rest),
					)),
					Err((raw_prefix, err)) => {
						tracing::warn!(error = %err, "Failed to tag DASH M4A download; serving untagged");
						Ok(Box::pin(
							stream::once(std::future::ready(Ok(Bytes::from(raw_prefix))))
								.chain(stream::iter(tail_chunks.into_iter().map(Ok)))
								.chain(rest),
						))
					}
				};
			} else if matches!(layout, Mp4PrefixLayout::Unsupported) {
				return Ok(Box::pin(
					stream::iter(chunks.into_iter().map(Ok)).chain(rest),
				));
			}
		}

		if total_len as u64 > MAX_IN_MEMORY_MP4_TAG_BYTES {
			return Ok(Box::pin(
				stream::iter(chunks.into_iter().map(Ok)).chain(rest),
			));
		}
	}

	let extra_hint = mp4::estimated_tag_overhead(meta);
	let mut buf = Vec::with_capacity(total_len.saturating_add(extra_hint));
	for chunk in chunks {
		buf.extend_from_slice(&chunk);
	}
	let userdata = mp4::build_mp4_userdata(meta);
	let tagged = match tokio::task::spawn_blocking(move || {
		mp4::tag_vec_with_userdata(buf, &userdata, extra_hint)
	})
	.await
	{
		Ok(Ok(tagged)) => Bytes::from(tagged),
		Ok(Err((raw, err))) => {
			tracing::warn!(error = %err, "Failed to tag DASH M4A download; serving untagged");
			Bytes::from(raw)
		}
		Err(err) => {
			return Err(ChunkError::Network(format!(
				"MP4 tagging task failed: {err}"
			)));
		}
	};
	Ok(Box::pin(stream::once(std::future::ready(Ok(tagged)))))
}

pub fn build_dash_chunk_stream(
	urls: Vec<String>,
	client: reqwest::Client,
	concurrency: usize,
	config: ChunkFetchConfig,
) -> impl Stream<Item = Result<Bytes, ChunkError>> {
	build_dash_inner(urls, client, concurrency, config, MediaGuard::default())
}

fn build_dash_inner(
	urls: Vec<String>,
	client: reqwest::Client,
	concurrency: usize,
	config: ChunkFetchConfig,
	guard: MediaGuard,
) -> impl Stream<Item = Result<Bytes, ChunkError>> {
	stream::iter(urls)
		.map(move |url| {
			let client = client.clone();
			let guard = guard.clone();
			async move {
				let segment_urls = [url];
				guard
					.run(fetch_upstream_hedged_bytes(
						&client,
						&segment_urls,
						None,
						config,
					))
					.await
					.map(|res| res.bytes)
					.inspect_err(|err| {
						tracing::error!(
							error = %err,
							url = %segment_urls[0],
							"Failed to fetch DASH segment"
						);
					})
			}
		})
		.buffered(concurrency.max(1))
}

fn parse_dash_manifest(xml: &str) -> Result<DashManifest, String> {
	let mut reader = Reader::from_str(xml);
	reader.config_mut().trim_text(true);

	let mut urls = Vec::new();
	let mut mime_type = String::new();
	let mut codecs = String::new();
	let mut init_url = None;
	let mut media_url = None;
	let mut start_number = 1u64;
	let mut total_segments = 0u64;
	let mut total_ticks = 0u64;
	let mut timescale = 0u64;

	let mut buf = Vec::new();
	loop {
		match reader.read_event_into(&mut buf) {
			Ok(Event::Empty(ref e)) | Ok(Event::Start(ref e)) => match e.name().as_ref() {
				b"AdaptationSet" | b"Representation" => {
					for attr in e.attributes().flatten() {
						match attr.key.as_ref() {
							b"mimeType" => {
								mime_type = attr
									.normalized_value(quick_xml::XmlVersion::Explicit1_1)
									.unwrap_or_default()
									.into_owned();
							}
							b"codecs" => {
								codecs = attr
									.normalized_value(quick_xml::XmlVersion::Explicit1_1)
									.unwrap_or_default()
									.into_owned();
							}
							_ => {}
						}
					}
				}
				b"SegmentTemplate" => {
					for attr in e.attributes().flatten() {
						match attr.key.as_ref() {
							b"initialization" => {
								init_url = Some(
									attr.normalized_value(quick_xml::XmlVersion::Explicit1_1)
										.unwrap_or_default()
										.into_owned(),
								);
							}
							b"media" => {
								media_url = Some(
									attr.normalized_value(quick_xml::XmlVersion::Explicit1_1)
										.unwrap_or_default()
										.into_owned(),
								);
							}
							b"timescale" => {
								timescale = attr
									.normalized_value(quick_xml::XmlVersion::Explicit1_1)
									.unwrap_or_default()
									.parse()
									.unwrap_or(0);
							}
							b"startNumber" => {
								start_number = attr
									.normalized_value(quick_xml::XmlVersion::Explicit1_1)
									.unwrap_or_default()
									.parse()
									.unwrap_or(1);
							}
							_ => {}
						}
					}
				}
				b"S" => {
					let mut r = 0;
					let mut d = 0u64;
					for attr in e.attributes().flatten() {
						match attr.key.as_ref() {
							b"r" => {
								r = attr
									.normalized_value(quick_xml::XmlVersion::Explicit1_1)
									.unwrap_or_default()
									.parse::<u64>()
									.unwrap_or(0);
							}
							b"d" => {
								d = attr
									.normalized_value(quick_xml::XmlVersion::Explicit1_1)
									.unwrap_or_default()
									.parse()
									.unwrap_or(0);
							}
							_ => {}
						}
					}
					total_segments = total_segments.saturating_add(r.saturating_add(1));
					total_ticks = total_ticks.saturating_add(d.saturating_mul(r.saturating_add(1)));
				}
				b"BaseURL" => {
					if let Ok(Event::Text(e)) = reader.read_event_into(&mut buf) {
						let url = String::from_utf8_lossy(e.as_ref()).into_owned();
						if !url.is_empty() {
							urls.push(url);
						}
					}
				}
				_ => {}
			},
			Ok(Event::Eof) => break,
			Err(e) => return Err(e.to_string()),
			_ => {}
		}
		buf.clear();
	}

	tracing::debug!(
		"Parsed DASH manifest: {} segments, init URL: {:?}, media URL template: {:?}",
		total_segments,
		init_url,
		media_url
	);

	let reserve_hint = usize::from(init_url.is_some())
		.saturating_add(usize::try_from(total_segments).unwrap_or(0).min(4096));
	urls.reserve(reserve_hint);

	if let Some(init) = init_url {
		urls.push(init);
	}
	if let Some(media) = media_url {
		if let Some((prefix, suffix)) = media.split_once("$Number$") {
			if !suffix.contains("$Number$") {
				let base_len = prefix.len() + suffix.len() + 10;
				for i in 0..total_segments {
					let num = start_number.saturating_add(i);
					let mut url = String::with_capacity(base_len);
					url.push_str(prefix);
					let _ = write!(url, "{num}");
					url.push_str(suffix);
					urls.push(url);
				}
			} else {
				let parts: Vec<&str> = media.split("$Number$").collect();
				let base_len = media.len() + 10;
				for i in 0..total_segments {
					let num = start_number.saturating_add(i);
					let mut url = String::with_capacity(base_len);
					for (idx, part) in parts.iter().enumerate() {
						if idx > 0 {
							let _ = write!(url, "{num}");
						}
						url.push_str(part);
					}
					urls.push(url);
				}
			}
		} else {
			for _ in 0..total_segments {
				urls.push(media.clone());
			}
		}
	}

	if urls.is_empty() {
		return Err("No URLs found in DASH manifest".to_string());
	}

	Ok(DashManifest {
		mime_type,
		codecs,
		total_ticks,
		timescale,
		urls,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_parse_dash_manifest_template_urls() {
		let dash_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
		<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
			<Period>
				<AdaptationSet mimeType="audio/flac">
					<SegmentTemplate initialization="init.mp4" media="segment_$Number$.m4s" startNumber="1">
						<SegmentTimeline>
							<S r="2" />
						</SegmentTimeline>
					</SegmentTemplate>
				</AdaptationSet>
			</Period>
		</MPD>"#;

		let manifest = DashManifestParser::parse(dash_xml).expect("Failed to parse DASH manifest");
		assert_eq!(manifest.mime_type, "audio/flac");
		assert_eq!(manifest.urls.len(), 4);
		assert_eq!(manifest.urls[0], "init.mp4");
		assert_eq!(manifest.urls[1], "segment_1.m4s");
		assert_eq!(manifest.urls[2], "segment_2.m4s");
		assert_eq!(manifest.urls[3], "segment_3.m4s");
	}

	#[test]
	fn test_parse_dash_manifest_base_url() {
		let dash_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
		<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
			<Period>
				<AdaptationSet mimeType="audio/mp4">
					<BaseURL>https://stream.tidal.com/chunk1.mp4</BaseURL>
					<BaseURL>https://stream.tidal.com/chunk2.mp4</BaseURL>
				</AdaptationSet>
			</Period>
		</MPD>"#;

		let manifest =
			DashManifestParser::parse(dash_xml).expect("Failed to parse BaseURL manifest");
		assert_eq!(manifest.mime_type, "audio/mp4");
		assert_eq!(manifest.urls.len(), 2);
		assert_eq!(manifest.urls[0], "https://stream.tidal.com/chunk1.mp4");
		assert_eq!(manifest.urls[1], "https://stream.tidal.com/chunk2.mp4");
	}

	#[test]
	fn test_parse_dash_manifest_invalid_xml() {
		let result = DashManifestParser::parse("<invalid>xml");
		assert!(result.is_err() || result.unwrap().urls.is_empty());
	}

	#[test]
	fn test_default_dash_concurrency_clamps_and_updates() {
		let original = default_dash_concurrency();
		set_default_dash_concurrency(12);
		assert_eq!(default_dash_concurrency(), 12);
		set_default_dash_concurrency(0);
		assert_eq!(default_dash_concurrency(), 1);
		set_default_dash_concurrency(original);
	}

	#[test]
	fn test_parse_dash_manifest_multi_number_placeholder_and_extra_attrs() {
		let dash_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
		<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
			<Period>
				<AdaptationSet id="0" contentType="audio" mimeType="audio/mp4" codecs="mp4a.40.2" segmentAlignment="true">
					<Representation id="1" bandwidth="320000" audioSamplingRate="44100">
						<SegmentTemplate initialization="init.m4s" media="seg_$Number$_copy_$Number$.m4s" startNumber="5" timescale="44100">
							<SegmentTimeline>
								<S t="0" d="88200" r="1" />
							</SegmentTimeline>
						</SegmentTemplate>
					</Representation>
				</AdaptationSet>
			</Period>
		</MPD>"#;

		let manifest = DashManifestParser::parse(dash_xml).unwrap();
		assert_eq!(manifest.mime_type, "audio/mp4");
		assert_eq!(manifest.codecs, "mp4a.40.2");
		assert_eq!(manifest.timescale, 44100);
		assert_eq!(manifest.total_ticks, 176_400);
		assert_eq!(
			manifest.urls,
			vec!["init.m4s", "seg_5_copy_5.m4s", "seg_6_copy_6.m4s",]
		);
	}

	#[tokio::test]
	async fn test_tag_dash_mp4_stream_streams_without_buffering_media_segments() {
		use futures_util::stream::TryStreamExt;
		use std::sync::Arc;
		use std::sync::atomic::{AtomicBool, Ordering};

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

		let ftyp = mp4_box(b"ftyp", b"iso5\0\0\0\0iso5dash");
		let mut mvhd_body = vec![0u8; 96];
		mvhd_body[8..12].copy_from_slice(&44_100u32.to_be_bytes());
		let moov = mp4_box(b"moov", &full_box(b"mvhd", &mvhd_body));
		let init_segment = Bytes::from([ftyp, moov].concat());
		let media_segment = Bytes::from(
			[
				mp4_box(b"moof", &[0u8; 16]),
				mp4_box(b"mdat", b"STREAMED_DASH_AAC_FRAMES"),
			]
			.concat(),
		);

		let fetched_media_segment = Arc::new(AtomicBool::new(false));
		let fetched_flag = Arc::clone(&fetched_media_segment);
		let seg_clone = media_segment.clone();
		let rest: MediaByteStream = Box::pin(stream::once(async move {
			fetched_flag.store(true, Ordering::SeqCst);
			Ok(seg_clone)
		}));

		let meta = TrackMetadata {
			title: Some("Streamed DASH Track".to_string()),
			artists: vec!["Stream Artist".to_string()],
			..Default::default()
		};

		let tagged_stream = tag_dash_mp4_stream(init_segment.clone(), rest, &meta)
			.await
			.unwrap();
		// Media segment MUST NOT have been pulled yet — proves zero full-track buffering!
		assert!(!fetched_media_segment.load(Ordering::SeqCst));

		let out: Vec<u8> = tagged_stream
			.try_collect::<Vec<_>>()
			.await
			.unwrap()
			.concat();
		assert!(fetched_media_segment.load(Ordering::SeqCst));

		let expected = mp4::tag_bytes(
			Bytes::from([init_segment.as_ref(), media_segment.as_ref()].concat()),
			&meta,
		)
		.unwrap();
		assert_eq!(out, expected.as_ref());
	}
}
