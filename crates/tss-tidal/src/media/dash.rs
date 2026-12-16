use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use futures_util::stream::{self, Stream, StreamExt};
use quick_xml::Reader;
use quick_xml::events::Event;

use super::manifest::FlacRemux;
use super::remux::remux_mp4_to_flac;
use super::tagging::{AudioFormat, TrackMetadata, mp4};
use super::upstream::{
	ChunkError, ChunkFetchConfig, MAX_IN_MEMORY_MP4_TAG_BYTES, MediaByteStream, STREAM_CONCURRENCY,
	fetch_upstream_hedged,
};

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
	let stream: MediaByteStream = Box::pin(build_dash_chunk_stream(
		urls,
		client,
		concurrency.max(1),
		config,
	));
	match remux_flac {
		Some(remux) => remux_mp4_to_flac(stream, remux, metadata).await,
		None => {
			let mut primed = prime_stream(stream).await?;
			let Some(meta) = metadata.filter(|m| !m.is_empty()) else {
				return Ok(primed);
			};
			let Some(first) = primed.next().await else {
				return Err(ChunkError::Network("empty DASH stream".to_string()));
			};
			let first = first?;
			if AudioFormat::from_bytes(&first) != Some(AudioFormat::Mp4) {
				return Ok(Box::pin(
					stream::once(std::future::ready(Ok(first))).chain(primed),
				));
			}

			let mut buf = Vec::from(first);
			while let Some(chunk) = primed.next().await {
				let chunk = chunk?;
				if buf.len().saturating_add(chunk.len()) as u64 > MAX_IN_MEMORY_MP4_TAG_BYTES {
					buf.extend_from_slice(&chunk);
					return Ok(Box::pin(
						stream::once(std::future::ready(Ok(Bytes::from(buf)))).chain(primed),
					));
				}
				buf.extend_from_slice(&chunk);
			}

			let tagged = match mp4::tag_vec(buf, meta) {
				Ok(tagged) => Bytes::from(tagged),
				Err((raw, err)) => {
					tracing::warn!(error = %err, "Failed to tag DASH M4A download; serving untagged");
					Bytes::from(raw)
				}
			};
			Ok(Box::pin(stream::once(std::future::ready(Ok(tagged)))))
		}
	}
}

pub(crate) async fn prime_stream(
	mut stream: MediaByteStream,
) -> Result<MediaByteStream, ChunkError> {
	let first = stream
		.next()
		.await
		.unwrap_or_else(|| Err(ChunkError::Network("empty DASH stream".to_string())))?;
	Ok(Box::pin(
		stream::once(std::future::ready(Ok(first))).chain(stream),
	))
}

pub fn build_dash_chunk_stream(
	urls: Vec<String>,
	client: reqwest::Client,
	concurrency: usize,
	config: ChunkFetchConfig,
) -> impl Stream<Item = Result<Bytes, ChunkError>> {
	stream::iter(urls)
		.map(move |url| {
			let client = client.clone();
			async move {
				let segment_urls = [url];
				fetch_upstream_hedged(&client, &segment_urls, None, config)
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
	let mut start_number = 1;
	let mut total_segments = 0u64;
	let mut total_ticks = 0u64;
	let mut timescale = 0u64;

	let mut buf = Vec::new();
	loop {
		match reader.read_event_into(&mut buf) {
			Ok(Event::Empty(ref e)) | Ok(Event::Start(ref e)) => match e.name().as_ref() {
				b"AdaptationSet" | b"Representation" => {
					for attr in e.attributes().flatten() {
						let value = attr
							.normalized_value(quick_xml::XmlVersion::Explicit1_1)
							.unwrap_or_default()
							.to_string();
						match attr.key.as_ref() {
							b"mimeType" => mime_type = value,
							b"codecs" => codecs = value,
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
										.to_string(),
								);
							}
							b"media" => {
								media_url = Some(
									attr.normalized_value(quick_xml::XmlVersion::Explicit1_1)
										.unwrap_or_default()
										.to_string(),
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
						let value = attr
							.normalized_value(quick_xml::XmlVersion::Explicit1_1)
							.unwrap_or_default();
						match attr.key.as_ref() {
							b"r" => r = value.parse::<u64>().unwrap_or(0),
							b"d" => d = value.parse().unwrap_or(0),
							_ => {}
						}
					}
					total_segments = total_segments.saturating_add(r.saturating_add(1));
					total_ticks = total_ticks.saturating_add(d.saturating_mul(r.saturating_add(1)));
				}
				b"BaseURL" => {
					if let Ok(Event::Text(e)) = reader.read_event_into(&mut buf) {
						let url = String::from_utf8_lossy(e.as_ref()).to_string();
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

	if let Some(init) = init_url {
		urls.push(init);
	}
	if let Some(media) = media_url {
		for i in 0..total_segments {
			let num = start_number + i;
			let url = media.replace("$Number$", &num.to_string());
			urls.push(url);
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
}
