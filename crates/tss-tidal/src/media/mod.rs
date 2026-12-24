pub mod cover;
pub mod dash;
mod gate;
pub use gate::MediaGate;
pub mod manifest;
pub mod remux;
pub mod tagging;
pub mod upstream;

pub use bytes::Bytes;
pub use cover::{CoverArtSize, fetch_cover_art, resolve_tidal_cover_art_url};
pub use dash::{
	DashManifest, DashManifestParser, default_dash_concurrency, open_dash_stream,
	open_dash_stream_with_concurrency, set_default_dash_concurrency,
};
pub use manifest::{FlacRemux, ManifestError, ParsedManifest, parse_playback_manifest};
pub use remux::{Fmp4ToFlacRemuxer, RemuxError, remux_mp4_to_flac};
pub use tagging::{
	AudioFormat, DEFAULT_TAG_VENDOR, ReplayGain, TagError, TrackMetadata, build_mp4_userdata,
	embed_flac_metadata, split_flac_metadata, tag_bytes, tag_bytes_auto, tag_file,
};
pub use upstream::{
	ByteRangeRequest, ChunkError, ChunkFetchConfig, ContentRange, INITIAL_CHUNK_SIZE,
	MAX_IN_MEMORY_MP4_TAG_BYTES, MediaByteStream, ResolvedBtsStream, RttRankedResolver,
	STREAM_CHUNK_SIZE, STREAM_CONCURRENCY, build_media_client, default_media_client,
	fetch_upstream_hedged, fetch_upstream_once, parse_content_range, resolve_bts_stream,
	resolve_byte_range,
};

pub fn content_type_extension(content_type: &str) -> &'static str {
	if content_type.contains("mp4") || content_type.contains("m4a") {
		"m4a"
	} else {
		"flac"
	}
}

pub fn sanitize_filename(title: &str) -> String {
	let mut cleaned = String::with_capacity(title.len());
	for c in title.chars() {
		if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
			cleaned.push('_');
		} else {
			cleaned.push(c);
		}
	}
	let trimmed = cleaned.trim().trim_matches('.').trim();
	if trimmed.len() == cleaned.len() {
		cleaned
	} else {
		trimmed.to_string()
	}
}

pub fn sanitize_filename_or(title: &str, fallback: &str) -> String {
	let cleaned = sanitize_filename(title);
	if cleaned.is_empty() {
		fallback.to_string()
	} else {
		cleaned
	}
}

pub struct OpenedStream {
	pub content_type: String,
	pub content_length: Option<u64>,
	pub stream: MediaByteStream,
}

pub async fn open_manifest_stream(
	client: reqwest::Client,
	manifest: ParsedManifest,
	metadata: Option<&TrackMetadata>,
	config: ChunkFetchConfig,
) -> Result<OpenedStream, ChunkError> {
	open_manifest_inner(
		client,
		manifest,
		metadata,
		config,
		gate::MediaGuard::default(),
	)
	.await
}

pub async fn open_manifest_stream_with_gate(
	client: reqwest::Client,
	manifest: ParsedManifest,
	metadata: Option<&TrackMetadata>,
	config: ChunkFetchConfig,
	gate: &MediaGate,
) -> Result<OpenedStream, ChunkError> {
	open_manifest_inner(client, manifest, metadata, config, gate.guard()).await
}

async fn open_manifest_inner(
	client: reqwest::Client,
	manifest: ParsedManifest,
	metadata: Option<&TrackMetadata>,
	config: ChunkFetchConfig,
	guard: gate::MediaGuard,
) -> Result<OpenedStream, ChunkError> {
	match manifest {
		ParsedManifest::Bts { urls, mime_type } => {
			let resolved =
				upstream::resolve_bts_inner(client, urls, mime_type, None, metadata, config, guard)
					.await?;
			Ok(OpenedStream {
				content_type: resolved.content_type,
				content_length: Some(resolved.content_length),
				stream: resolved.stream,
			})
		}
		ParsedManifest::Dash {
			urls,
			mime_type,
			remux_flac,
		} => {
			let stream = dash::open_dash_inner(
				urls,
				client,
				default_dash_concurrency(),
				config,
				remux_flac,
				metadata,
				guard,
			)
			.await?;
			Ok(OpenedStream {
				content_type: mime_type,
				content_length: None,
				stream,
			})
		}
	}
}
