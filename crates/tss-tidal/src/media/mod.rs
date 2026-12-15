pub mod cover;
pub mod dash;
pub mod flac;
pub mod manifest;
pub mod remux;
pub mod upstream;

pub use bytes::Bytes;
pub use cover::{CoverArtSize, fetch_cover_art, resolve_tidal_cover_art_url};
pub use dash::{DashManifest, DashManifestParser, open_dash_stream};
pub use flac::{DEFAULT_VORBIS_VENDOR, FlacMetadata, embed_flac_metadata};
pub use manifest::{FlacRemux, ManifestError, ParsedManifest, parse_playback_manifest};
pub use remux::{Fmp4ToFlacRemuxer, RemuxError, remux_mp4_to_flac};
pub use upstream::{
	ByteRangeRequest, ChunkError, ChunkFetchConfig, ContentRange, INITIAL_CHUNK_SIZE,
	MediaByteStream, ResolvedBtsStream, RttRankedResolver, STREAM_CHUNK_SIZE, STREAM_CONCURRENCY,
	build_media_client, default_media_client, fetch_upstream_hedged, fetch_upstream_once,
	parse_content_range, resolve_bts_stream, resolve_byte_range,
};

pub fn content_type_extension(content_type: &str) -> &'static str {
	if content_type.contains("mp4") || content_type.contains("m4a") {
		"m4a"
	} else {
		"flac"
	}
}

pub fn sanitize_filename(title: &str) -> String {
	let cleaned: String = title
		.chars()
		.map(|c| {
			if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
				'_'
			} else {
				c
			}
		})
		.collect();
	cleaned.trim().trim_matches('.').trim().to_string()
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
	flac_metadata: Option<&FlacMetadata>,
	config: ChunkFetchConfig,
) -> Result<OpenedStream, ChunkError> {
	match manifest {
		ParsedManifest::Bts { urls, mime_type } => {
			let resolved =
				resolve_bts_stream(client, urls, mime_type, None, flac_metadata, config).await?;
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
			let stream = open_dash_stream(urls, client, config, remux_flac, flac_metadata).await?;
			Ok(OpenedStream {
				content_type: mime_type,
				content_length: None,
				stream,
			})
		}
	}
}
