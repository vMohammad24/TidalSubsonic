use actix_web::{HttpMessage, HttpRequest, HttpResponse, Responder, web};
use async_zip::tokio::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use base64::{Engine as _, engine::general_purpose};
use futures_util::AsyncWriteExt;
use serde::Deserialize;
use std::sync::LazyLock;
use std::time::Duration;
use tokio_util::io::ReaderStream;

use crate::api::subsonic::models::SubsonicResponseWrapper;
use crate::api::subsonic::response::SubsonicResponder;
use crate::metrics::Metrics;
use crate::tidal::models::{PlaybackInfo, Track};

use futures_util::stream::{self, StreamExt, TryStreamExt};
use quick_xml::Reader;
use quick_xml::events::Event;

#[derive(Deserialize)]
pub struct GetCoverArtQuery {
	pub id: String,
}

pub async fn get_cover_art(
	query: web::Query<GetCoverArtQuery>,
	req: actix_web::HttpRequest,
) -> impl Responder {
	let id = query.id.trim();

	if let Some(image_url) = resolve_tidal_cover_art_url(id) {
		return HttpResponse::Found()
			.append_header(("Location", image_url))
			.finish();
	}

	if let Ok(numeric_id) = id.parse::<i64>() {
		let api = req
			.extensions()
			.get::<crate::api::subsonic::middleware::SubsonicContext>()
			.map(|ctx| ctx.tidal_api.clone());

		if let Some(api) = api {
			let mut cover_ref = None;

			if let Ok(track) = api.get_track(numeric_id).await {
				cover_ref = track.album.cover;
			}

			if cover_ref.is_none()
				&& let Ok(album) = api.get_album(numeric_id).await
			{
				cover_ref = album.cover;
			}

			if cover_ref.is_none()
				&& let Ok(artist) = api.get_artist(numeric_id).await
			{
				cover_ref = artist.picture.or(artist.selected_album_cover_fallback);
			}

			if let Some(image_url) = cover_ref.as_deref().and_then(resolve_tidal_cover_art_url) {
				return HttpResponse::Found()
					.append_header(("Location", image_url))
					.finish();
			}
		}
	}

	HttpResponse::NotFound().finish()
}

fn is_valid_tidal_uuid(value: &str) -> bool {
	value.len() == 36
		&& value.chars().filter(|c| *c == '-').count() == 4
		&& uuid::Uuid::parse_str(value).is_ok()
}

fn is_valid_collage_segment(value: &str) -> bool {
	!value.is_empty()
		&& value
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn resolve_tidal_cover_art_url(reference: &str) -> Option<String> {
	if reference.contains("://") {
		let parsed = reqwest::Url::parse(reference).ok()?;
		if !matches!(parsed.scheme(), "http" | "https") {
			return None;
		}
		if !parsed.username().is_empty() || parsed.password().is_some() {
			return None;
		}
		let host = parsed.host_str()?;
		if !host.eq_ignore_ascii_case("resources.tidal.com")
			&& !host.eq_ignore_ascii_case("images.tidal.com")
		{
			return None;
		}
		return Some(parsed.to_string());
	}

	if is_valid_tidal_uuid(reference) {
		return Some(format!(
			"https://resources.tidal.com/images/{}/750x750.jpg",
			reference.replace('-', "/")
		));
	}

	if let Some(stripped) = reference.strip_prefix("COLLAGE:")
		&& let Some(first) = stripped.split(',').next()
		&& is_valid_collage_segment(first)
	{
		return Some(format!(
			"https://resources.tidal.com/images/{}/750x750.jpg",
			first.replace('-', "/")
		));
	}

	None
}

#[derive(Deserialize)]
pub struct StreamQuery {
	pub id: String,
}

#[derive(Deserialize)]
pub struct DownloadQuery {
	pub id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
	urls: Vec<String>,
	mime_type: Option<String>,
}

const INITIAL_CHUNK_SIZE: u64 = 512 * 1024;
const STREAM_CHUNK_SIZE: u64 = 1024 * 1024;
const STREAM_CONCURRENCY: usize = 4;
const INITIAL_HEDGE_DELAY: Duration = Duration::from_millis(800);
const CHUNK_HEDGE_DELAY: Duration = Duration::from_millis(1500);
const CHUNK_RETRY_BASE_DELAY: Duration = Duration::from_millis(150);
const CHUNK_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(6);
const CHUNK_MAX_ATTEMPTS: usize = 4;
const DNS_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const DNS_CACHE_TTL: Duration = Duration::from_secs(300);

struct RttRankedResolver {
	cache: moka::future::Cache<String, std::sync::Arc<Vec<std::net::SocketAddr>>>,
}

impl RttRankedResolver {
	fn new() -> Self {
		Self {
			cache: moka::future::Cache::builder()
				.max_capacity(256)
				.time_to_live(DNS_CACHE_TTL)
				.build(),
		}
	}
}

async fn rank_addrs_by_rtt(
	addrs: Vec<std::net::SocketAddr>,
	probe_port: u16,
	probe_timeout: Duration,
) -> Vec<std::net::SocketAddr> {
	if addrs.len() <= 1 {
		return addrs;
	}

	let mut probed: Vec<(Duration, usize, std::net::SocketAddr)> =
		stream::iter(addrs.into_iter().enumerate())
			.map(|(idx, addr)| async move {
				let probe_addr = std::net::SocketAddr::new(addr.ip(), probe_port);
				let started = std::time::Instant::now();
				let rtt = match tokio::time::timeout(
					probe_timeout,
					tokio::net::TcpStream::connect(probe_addr),
				)
				.await
				{
					Ok(Ok(_)) => started.elapsed(),
					_ => Duration::MAX,
				};
				(rtt, idx, std::net::SocketAddr::new(addr.ip(), 0))
			})
			.buffer_unordered(8)
			.collect()
			.await;

	probed.sort_by_key(|(rtt, idx, _)| (*rtt, *idx));
	probed.into_iter().map(|(_, _, addr)| addr).collect()
}

impl reqwest::dns::Resolve for RttRankedResolver {
	fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
		let cache = self.cache.clone();
		let host = name.as_str().to_string();
		Box::pin(async move {
			let addrs = cache
				.try_get_with(host.clone(), async {
					let mut seen = std::collections::HashSet::new();
					let resolved: Vec<std::net::SocketAddr> =
						tokio::net::lookup_host((host.as_str(), 443))
							.await?
							.filter(|addr| seen.insert(addr.ip()))
							.collect();
					let ranked = rank_addrs_by_rtt(resolved, 443, DNS_PROBE_TIMEOUT).await;
					tracing::debug!(host = %host, addrs = ?ranked, "ranked DNS addresses by RTT");
					Ok::<_, std::io::Error>(std::sync::Arc::new(ranked))
				})
				.await
				.map_err(|err| -> Box<dyn std::error::Error + Send + Sync> {
					Box::new(std::io::Error::other(err.to_string()))
				})?;

			let iter: reqwest::dns::Addrs = Box::new((*addrs).clone().into_iter());
			Ok(iter)
		})
	}
}

static STREAM_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
	let builder = reqwest::Client::builder()
		.http1_only()
		.dns_resolver(std::sync::Arc::new(RttRankedResolver::new()))
		.connect_timeout(Duration::from_secs(4))
		.pool_idle_timeout(Duration::from_secs(30))
		.pool_max_idle_per_host(8);

	#[cfg(debug_assertions)]
	let builder = builder.danger_accept_invalid_certs(true);

	builder.build().unwrap_or_default()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteRangeRequest {
	FromTo(u64, u64),
	From(u64),
	Suffix(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentRange {
	Bytes {
		start: u64,
		end: u64,
		total: Option<u64>,
	},
	Unsatisfied {
		total: u64,
	},
}

fn parse_range_header(header: &str) -> Option<ByteRangeRequest> {
	let spec = header.trim().strip_prefix("bytes=")?.trim();
	if spec.is_empty() || spec.contains(',') {
		return None;
	}
	let (start_str, end_str) = spec.split_once('-')?;
	let start_str = start_str.trim();
	let end_str = end_str.trim();

	if start_str.is_empty() {
		let suffix = end_str.parse::<u64>().ok()?;
		Some(ByteRangeRequest::Suffix(suffix))
	} else if end_str.is_empty() {
		let start = start_str.parse::<u64>().ok()?;
		Some(ByteRangeRequest::From(start))
	} else {
		let start = start_str.parse::<u64>().ok()?;
		let end = end_str.parse::<u64>().ok()?;
		Some(ByteRangeRequest::FromTo(start, end))
	}
}

fn resolve_byte_range(range: ByteRangeRequest, total_size: u64) -> Option<(u64, u64)> {
	if total_size == 0 {
		return None;
	}
	match range {
		ByteRangeRequest::FromTo(start, end) => {
			if start > end || start >= total_size {
				None
			} else {
				Some((start, end.min(total_size - 1)))
			}
		}
		ByteRangeRequest::From(start) => {
			if start >= total_size {
				None
			} else {
				Some((start, total_size - 1))
			}
		}
		ByteRangeRequest::Suffix(len) => {
			if len == 0 {
				None
			} else {
				Some((total_size.saturating_sub(len), total_size - 1))
			}
		}
	}
}

fn parse_content_range(header: &str) -> Option<ContentRange> {
	let spec = header.trim().strip_prefix("bytes ")?.trim();
	let (range_part, total_part) = spec.split_once('/')?;
	let total = if total_part.trim() == "*" {
		None
	} else {
		Some(total_part.trim().parse::<u64>().ok()?)
	};

	if range_part.trim() == "*" {
		return total.map(|total| ContentRange::Unsatisfied { total });
	}

	let (start_str, end_str) = range_part.split_once('-')?;
	let start = start_str.trim().parse::<u64>().ok()?;
	let end = end_str.trim().parse::<u64>().ok()?;
	if start > end {
		return None;
	}

	Some(ContentRange::Bytes { start, end, total })
}

fn build_chunk_ranges(start: u64, end: u64, chunk_size: u64) -> Vec<(u64, u64)> {
	if start > end || chunk_size == 0 {
		return Vec::new();
	}
	let mut ranges = Vec::new();
	let mut pos = start;
	while pos <= end {
		let chunk_end = pos.saturating_add(chunk_size - 1).min(end);
		ranges.push((pos, chunk_end));
		if chunk_end == u64::MAX {
			break;
		}
		pos = chunk_end + 1;
	}
	ranges
}

#[derive(Debug)]
enum ChunkError {
	Network(String),
	Timeout,
	UpstreamStatus(reqwest::StatusCode),
	RangeNotSatisfiable(Option<u64>),
	Truncated { expected: u64, actual: u64 },
}

impl ChunkError {
	fn is_retryable(&self) -> bool {
		match self {
			Self::Network(_) | Self::Timeout | Self::Truncated { .. } => true,
			Self::UpstreamStatus(status) => {
				status.is_server_error()
					|| *status == reqwest::StatusCode::TOO_MANY_REQUESTS
					|| *status == reqwest::StatusCode::REQUEST_TIMEOUT
			}
			Self::RangeNotSatisfiable(_) => false,
		}
	}
}

impl std::fmt::Display for ChunkError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Network(e) => write!(f, "network error: {e}"),
			Self::Timeout => write!(f, "chunk fetch timed out"),
			Self::UpstreamStatus(s) => write!(f, "upstream status {s}"),
			Self::RangeNotSatisfiable(total) => write!(f, "range not satisfiable ({total:?})"),
			Self::Truncated { expected, actual } => {
				write!(
					f,
					"truncated chunk: expected {expected} bytes, got {actual}"
				)
			}
		}
	}
}

type MediaByteStream = std::pin::Pin<
	Box<dyn futures_util::Stream<Item = Result<actix_web::web::Bytes, ChunkError>> + Send>,
>;

fn chunk_error_to_actix(err: ChunkError) -> actix_web::Error {
	match err {
		ChunkError::Timeout => actix_web::error::ErrorGatewayTimeout("upstream media timeout"),
		_ => actix_web::error::ErrorBadGateway("upstream media error"),
	}
}

enum ParsedManifest {
	Bts {
		urls: Vec<String>,
		mime_type: Option<String>,
	},
	Dash {
		urls: Vec<String>,
		mime_type: String,
		remux_flac: Option<FlacRemux>,
	},
}

#[derive(Clone, Copy)]
struct FlacRemux {
	ticks: u64,
	timescale: u64,
}

enum ManifestError {
	Missing,
	InvalidBase64,
	Unsupported,
}

fn content_type_extension(content_type: &str) -> &'static str {
	if content_type.contains("mp4") || content_type.contains("m4a") {
		"m4a"
	} else {
		"flac"
	}
}

fn sanitize_filename(title: &str) -> String {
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

fn sanitize_filename_or(title: &str, fallback: &str) -> String {
	let cleaned = sanitize_filename(title);
	if cleaned.is_empty() {
		fallback.to_string()
	} else {
		cleaned
	}
}

fn attachment_header_with_ext(title: &str, ext: &str) -> String {
	let fallback = if ext == "zip" { "album" } else { "track" };
	let sanitized = sanitize_filename_or(title, fallback);
	let ascii_raw: String = sanitized
		.chars()
		.map(|c| {
			if c.is_ascii_graphic() || c == ' ' {
				c
			} else {
				'_'
			}
		})
		.collect();
	let ascii_fallback = ascii_raw.trim().trim_matches('.').trim();
	let ascii_name = if ascii_fallback.is_empty() {
		fallback
	} else {
		ascii_fallback
	};
	if sanitized == ascii_name {
		format!("attachment; filename=\"{ascii_name}.{ext}\"")
	} else {
		format!(
			"attachment; filename=\"{ascii_name}.{ext}\"; filename*=UTF-8''{}.{ext}",
			urlencoding::encode(&sanitized)
		)
	}
}

fn attachment_header(title: &str, content_type: &str) -> String {
	attachment_header_with_ext(title, content_type_extension(content_type))
}

fn parse_playback_manifest(info: &PlaybackInfo) -> Result<ParsedManifest, ManifestError> {
	let manifest_b64 = info.manifest.as_deref().ok_or(ManifestError::Missing)?;
	let decoded = general_purpose::STANDARD
		.decode(manifest_b64)
		.map_err(|_| ManifestError::InvalidBase64)?;
	let decoded_str = String::from_utf8_lossy(&decoded);
	let mime_type = info.manifest_mime_type.as_deref().unwrap_or("");

	if mime_type == "application/vnd.tidal.bts" {
		let manifest: Manifest =
			serde_json::from_str(&decoded_str).map_err(|_| ManifestError::Unsupported)?;
		if manifest.urls.is_empty() {
			return Err(ManifestError::Unsupported);
		}
		Ok(ParsedManifest::Bts {
			urls: manifest.urls,
			mime_type: manifest.mime_type,
		})
	} else if mime_type == "application/dash+xml" {
		let manifest =
			DashManifestParser::parse(&decoded_str).map_err(|_| ManifestError::Unsupported)?;
		let remux_flac = (manifest.mime_type.contains("mp4")
			&& manifest.codecs.eq_ignore_ascii_case("flac"))
		.then_some(FlacRemux {
			ticks: manifest.total_ticks,
			timescale: manifest.timescale,
		});
		let content_type = if remux_flac.is_some() || manifest.mime_type.is_empty() {
			"audio/flac".to_string()
		} else {
			manifest.mime_type
		};
		Ok(ParsedManifest::Dash {
			urls: manifest.urls,
			mime_type: content_type,
			remux_flac,
		})
	} else {
		Err(ManifestError::Unsupported)
	}
}

struct UpstreamResponse {
	bytes: actix_web::web::Bytes,
	content_type: Option<String>,
	partial: bool,
	start: u64,
	end: u64,
	total_size: Option<u64>,
}

async fn fetch_upstream_once(
	client: &reqwest::Client,
	url: &str,
	range: Option<(u64, u64)>,
	timeout: Duration,
) -> Result<UpstreamResponse, ChunkError> {
	let fut = async {
		let mut req = client.get(url);
		if let Some((start, end)) = range {
			req = req.header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
		}

		let res = req
			.send()
			.await
			.map_err(|e| ChunkError::Network(e.to_string()))?;

		let status = res.status();
		if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
			let total = res
				.headers()
				.get(reqwest::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok())
				.and_then(parse_content_range)
				.and_then(|cr| match cr {
					ContentRange::Unsatisfied { total } => Some(total),
					ContentRange::Bytes { total, .. } => total,
				});
			return Err(ChunkError::RangeNotSatisfiable(total));
		}

		if status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
			return Err(ChunkError::UpstreamStatus(status));
		}

		let content_type = res
			.headers()
			.get(reqwest::header::CONTENT_TYPE)
			.and_then(|v| v.to_str().ok())
			.map(str::to_string);

		let content_range = res
			.headers()
			.get(reqwest::header::CONTENT_RANGE)
			.and_then(|v| v.to_str().ok())
			.and_then(parse_content_range);

		let content_length = res
			.headers()
			.get(reqwest::header::CONTENT_LENGTH)
			.and_then(|v| v.to_str().ok())
			.and_then(|v| v.parse::<u64>().ok());

		let bytes = res
			.bytes()
			.await
			.map_err(|e| ChunkError::Network(e.to_string()))?;

		if status == reqwest::StatusCode::PARTIAL_CONTENT {
			let fallback_start = range.map_or(0, |(start, _)| start);
			let (actual_start, actual_end, total_size) = match content_range {
				Some(ContentRange::Bytes { start, end, total }) => (start, end, total),
				_ => (
					fallback_start,
					fallback_start.saturating_add(bytes.len().saturating_sub(1) as u64),
					None,
				),
			};
			let expected = actual_end.saturating_sub(actual_start).saturating_add(1);
			if bytes.len() as u64 != expected {
				return Err(ChunkError::Truncated {
					expected,
					actual: bytes.len() as u64,
				});
			}
			Ok(UpstreamResponse {
				bytes,
				content_type,
				partial: true,
				start: actual_start,
				end: actual_end,
				total_size,
			})
		} else {
			if let Some(expected) = content_length
				&& bytes.len() as u64 != expected
			{
				return Err(ChunkError::Truncated {
					expected,
					actual: bytes.len() as u64,
				});
			}
			let total = bytes.len() as u64;
			Ok(UpstreamResponse {
				bytes,
				content_type,
				partial: false,
				start: 0,
				end: total.saturating_sub(1),
				total_size: Some(total),
			})
		}
	};

	tokio::time::timeout(timeout, fut)
		.await
		.map_err(|_| ChunkError::Timeout)?
}

#[derive(Clone, Copy)]
struct ChunkFetchConfig {
	initial_hedge_delay: Duration,
	hedge_delay: Duration,
	retry_base_delay: Duration,
	attempt_timeout: Duration,
}

impl ChunkFetchConfig {
	const DEFAULT: Self = Self {
		initial_hedge_delay: INITIAL_HEDGE_DELAY,
		hedge_delay: CHUNK_HEDGE_DELAY,
		retry_base_delay: CHUNK_RETRY_BASE_DELAY,
		attempt_timeout: CHUNK_ATTEMPT_TIMEOUT,
	};

	fn for_initial(self) -> Self {
		Self {
			hedge_delay: self.initial_hedge_delay,
			..self
		}
	}
}

async fn fetch_upstream_hedged(
	client: &reqwest::Client,
	urls: &[String],
	range: Option<(u64, u64)>,
	config: ChunkFetchConfig,
) -> Result<UpstreamResponse, ChunkError> {
	if urls.is_empty() {
		return Err(ChunkError::Network("no upstream URLs".to_string()));
	}

	let mut last_err = None;
	for attempt in 0..CHUNK_MAX_ATTEMPTS {
		let primary_url = &urls[attempt % urls.len()];
		let hedge_url = &urls[(attempt + 1) % urls.len()];

		let primary = fetch_upstream_once(client, primary_url, range, config.attempt_timeout);
		tokio::pin!(primary);

		let res = tokio::select! {
			r = &mut primary => r,
			_ = tokio::time::sleep(config.hedge_delay) => {
				tracing::debug!(attempt, ?range, "hedging slow upstream fetch");
				let hedge = fetch_upstream_once(client, hedge_url, range, config.attempt_timeout);
				tokio::pin!(hedge);
				tokio::select! {
					r = &mut primary => {
						if r.is_ok() { r } else { hedge.await }
					}
					r = &mut hedge => {
						if r.is_ok() { r } else { primary.await }
					}
				}
			}
		};

		match res {
			Ok(chunk) => return Ok(chunk),
			Err(err) if err.is_retryable() => {
				tracing::warn!(attempt, ?range, error = %err, "retrying upstream fetch");
				last_err = Some(err);
				if attempt + 1 < CHUNK_MAX_ATTEMPTS && !config.retry_base_delay.is_zero() {
					let backoff = config.retry_base_delay.saturating_mul(1u32 << attempt);
					tokio::time::sleep(backoff).await;
				}
			}
			Err(err) => return Err(err),
		}
	}

	Err(last_err.unwrap_or(ChunkError::Timeout))
}

#[derive(Clone)]
struct FlacMetadata {
	tags: Vec<(&'static str, String)>,
	cover_art: Option<actix_web::web::Bytes>,
}

impl FlacMetadata {
	fn from_track(
		track: &Track,
		info: &PlaybackInfo,
		cover_art: Option<actix_web::web::Bytes>,
	) -> Self {
		let mut tags = Vec::new();
		if !track.title.is_empty() {
			tags.push(("TITLE", track.title.clone()));
		}

		let artists: Vec<&str> = track
			.artists
			.iter()
			.map(|a| a.name.as_str())
			.filter(|n| !n.is_empty())
			.collect();
		if !artists.is_empty() {
			tags.push(("ARTIST", artists.join(", ")));
		} else if !track.artist.name.is_empty() {
			tags.push(("ARTIST", track.artist.name.clone()));
		}

		if !track.album.title.is_empty() {
			tags.push(("ALBUM", track.album.title.clone()));
		}

		let album_artist = track
			.album
			.artist
			.as_ref()
			.map(|a| a.name.as_str())
			.filter(|n| !n.is_empty())
			.or_else(|| (!track.artist.name.is_empty()).then_some(track.artist.name.as_str()));
		if let Some(album_artist) = album_artist {
			tags.push(("ALBUMARTIST", album_artist.to_string()));
		}

		if track.track_number > 0 {
			tags.push(("TRACKNUMBER", track.track_number.to_string()));
		}
		if let Some(total) = track.album.number_of_tracks
			&& total > 0
		{
			tags.push(("TRACKTOTAL", total.to_string()));
		}

		let disc_number = track.disc_number.unwrap_or(track.volume_number);
		if disc_number > 0 {
			tags.push(("DISCNUMBER", disc_number.to_string()));
		}
		if let Some(total) = track.album.number_of_volumes
			&& total > 0
		{
			tags.push(("DISCTOTAL", total.to_string()));
		}

		let date = track
			.release_date
			.as_deref()
			.or(track.album.release_date.as_deref())
			.or(track.stream_start_date.as_deref())
			.filter(|d| !d.is_empty());
		if let Some(date) = date {
			let formatted = date.get(..10).unwrap_or(date);
			tags.push(("DATE", formatted.to_string()));
		}

		let gains = [
			("REPLAYGAIN_TRACK_GAIN", info.track_replay_gain, true),
			(
				"REPLAYGAIN_TRACK_PEAK",
				info.track_peak_amplitude.or(track.peak),
				false,
			),
			(
				"REPLAYGAIN_ALBUM_GAIN",
				info.album_replay_gain.or(track.replay_gain),
				true,
			),
			("REPLAYGAIN_ALBUM_PEAK", info.album_peak_amplitude, false),
		];
		for (key, value, is_gain) in gains {
			if let Some(value) = value {
				tags.push((
					key,
					if is_gain {
						format!("{value:.2} dB")
					} else {
						format!("{value:.6}")
					},
				));
			}
		}

		Self { tags, cover_art }
	}
}

fn build_vorbis_comment_payload(tags: &[(&str, String)]) -> Option<Vec<u8>> {
	let vendor = b"tss";
	let mut payload = Vec::new();
	payload.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
	payload.extend_from_slice(vendor);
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

fn embed_flac_metadata(
	first_chunk: actix_web::web::Bytes,
	metadata: &FlacMetadata,
) -> (actix_web::web::Bytes, i64) {
	if !first_chunk.starts_with(b"fLaC") {
		return (first_chunk, 0);
	}

	let vorbis_payload = (!metadata.tags.is_empty())
		.then(|| build_vorbis_comment_payload(&metadata.tags))
		.flatten();
	let picture_payload = metadata
		.cover_art
		.as_deref()
		.and_then(build_picture_payload);
	if vorbis_payload.is_none() && picture_payload.is_none() {
		return (first_chunk, 0);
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
			return (first_chunk, 0);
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
		return (first_chunk, 0);
	}

	let mut extra_blocks: Vec<(u8, Vec<u8>)> = Vec::new();
	if let Some(payload) = vorbis_payload {
		extra_blocks.push((4, payload));
	}
	if let Some(payload) = picture_payload {
		extra_blocks.push((6, payload));
	}

	let total_blocks = existing_blocks.len() + extra_blocks.len();
	let extra_bytes: usize = extra_blocks.iter().map(|(_, b)| 4 + b.len()).sum();
	let mut out = Vec::with_capacity(first_chunk.len() + extra_bytes);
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

	let new_header_len = out.len();
	out.extend_from_slice(&first_chunk[pos..]);
	let delta = new_header_len as i64 - pos as i64;

	(actix_web::web::Bytes::from(out), delta)
}

async fn fetch_cover_art(
	client: &reqwest::Client,
	cover_ref: &str,
) -> Option<actix_web::web::Bytes> {
	let url = resolve_tidal_cover_art_url(cover_ref)?;
	fetch_upstream_once(client, &url, None, Duration::from_secs(3))
		.await
		.ok()
		.map(|res| res.bytes)
}

struct ResolvedBtsStream {
	content_type: String,
	total_size: u64,
	range_start: u64,
	range_end: u64,
	content_length: u64,
	is_partial: bool,
	accept_ranges: bool,
	stream: MediaByteStream,
}

async fn resolve_bts_stream(
	client: reqwest::Client,
	urls: Vec<String>,
	fallback_mime: Option<String>,
	range_header: Option<&str>,
	flac_metadata: Option<&FlacMetadata>,
	config: ChunkFetchConfig,
) -> Result<ResolvedBtsStream, HttpResponse> {
	let parsed_range = range_header.and_then(parse_range_header);

	let initial_config = config.for_initial();
	let (probe_start, probe_end, requested_range) = match parsed_range {
		None => (0, INITIAL_CHUNK_SIZE - 1, None),
		Some(ByteRangeRequest::From(start)) => (
			start,
			start.saturating_add(INITIAL_CHUNK_SIZE - 1),
			Some(ByteRangeRequest::From(start)),
		),
		Some(ByteRangeRequest::FromTo(start, end)) => {
			if start > end {
				return Err(HttpResponse::RangeNotSatisfiable().finish());
			}
			(
				start,
				end.min(start.saturating_add(INITIAL_CHUNK_SIZE - 1)),
				Some(ByteRangeRequest::FromTo(start, end)),
			)
		}
		Some(ByteRangeRequest::Suffix(len)) => {
			if len == 0 {
				return Err(HttpResponse::RangeNotSatisfiable().finish());
			}
			let probe =
				match fetch_upstream_hedged(&client, &urls, Some((0, 0)), initial_config).await {
					Ok(chunk) => chunk,
					Err(ChunkError::RangeNotSatisfiable(total)) => {
						let mut resp = HttpResponse::RangeNotSatisfiable();
						if let Some(total) = total {
							resp.append_header(("Content-Range", format!("bytes */{total}")));
						}
						return Err(resp.finish());
					}
					Err(err) => {
						tracing::error!(error = %err, "Failed to probe upstream audio length");
						return Err(HttpResponse::BadGateway().finish());
					}
				};
			let Some(total) = probe.total_size else {
				return Err(HttpResponse::BadGateway().finish());
			};
			let Some((start, end)) = resolve_byte_range(ByteRangeRequest::Suffix(len), total)
			else {
				return Err(HttpResponse::RangeNotSatisfiable()
					.append_header(("Content-Range", format!("bytes */{total}")))
					.finish());
			};
			(
				start,
				end.min(start.saturating_add(INITIAL_CHUNK_SIZE - 1)),
				Some(ByteRangeRequest::FromTo(start, end)),
			)
		}
	};

	let first_chunk = match fetch_upstream_hedged(
		&client,
		&urls,
		Some((probe_start, probe_end)),
		initial_config,
	)
	.await
	{
		Ok(chunk) => chunk,
		Err(ChunkError::RangeNotSatisfiable(total)) => {
			let mut resp = HttpResponse::RangeNotSatisfiable();
			if let Some(total) = total {
				resp.append_header(("Content-Range", format!("bytes */{total}")));
			}
			return Err(resp.finish());
		}
		Err(err) => {
			tracing::error!(error = %err, "Failed to fetch initial audio chunk");
			return Err(HttpResponse::BadGateway().finish());
		}
	};

	let content_type = first_chunk
		.content_type
		.or(fallback_mime)
		.unwrap_or_else(|| "audio/flac".to_string());

	let apply_flac_metadata =
		flac_metadata.filter(|_| requested_range.is_none() && content_type.contains("flac"));

	if !first_chunk.partial {
		let total_len = first_chunk.bytes.len() as u64;
		if let Some(req_range) = requested_range {
			let Some((start, end)) = resolve_byte_range(req_range, total_len) else {
				return Err(HttpResponse::RangeNotSatisfiable()
					.append_header(("Content-Range", format!("bytes */{total_len}")))
					.finish());
			};
			let slice = first_chunk.bytes.slice((start as usize)..=(end as usize));
			let content_length = slice.len() as u64;
			return Ok(ResolvedBtsStream {
				content_type,
				total_size: total_len,
				range_start: start,
				range_end: end,
				content_length,
				is_partial: true,
				accept_ranges: true,
				stream: Box::pin(stream::once(std::future::ready(Ok(slice)))),
			});
		}
		let (bytes, accept_ranges) = if let Some(meta) = apply_flac_metadata {
			let (tagged, _) = embed_flac_metadata(first_chunk.bytes, meta);
			(tagged, false)
		} else {
			(first_chunk.bytes, true)
		};
		let content_length = bytes.len() as u64;
		return Ok(ResolvedBtsStream {
			content_type,
			total_size: content_length,
			range_start: 0,
			range_end: content_length.saturating_sub(1),
			content_length,
			is_partial: false,
			accept_ranges,
			stream: Box::pin(stream::once(std::future::ready(Ok(bytes)))),
		});
	}

	let Some(total_size) = first_chunk.total_size else {
		return Err(HttpResponse::BadGateway().finish());
	};

	let (range_start, range_end, is_partial) = match requested_range {
		Some(req_range) => match resolve_byte_range(req_range, total_size) {
			Some((start, end)) => (start, end, true),
			None => {
				return Err(HttpResponse::RangeNotSatisfiable()
					.append_header(("Content-Range", format!("bytes */{total_size}")))
					.finish());
			}
		},
		None => {
			if total_size == 0 {
				return Ok(ResolvedBtsStream {
					content_type,
					total_size: 0,
					range_start: 0,
					range_end: 0,
					content_length: 0,
					is_partial: false,
					accept_ranges: true,
					stream: Box::pin(stream::empty()),
				});
			}
			(0, total_size - 1, false)
		}
	};

	if first_chunk.start != range_start || first_chunk.end < range_start {
		tracing::error!(
			expected_start = range_start,
			actual_start = first_chunk.start,
			actual_end = first_chunk.end,
			"Upstream returned mismatched Content-Range"
		);
		return Err(HttpResponse::BadGateway().finish());
	}

	let first_end = first_chunk.end.min(range_end);
	let first_len = first_end
		.saturating_sub(first_chunk.start)
		.saturating_add(1) as usize;
	let raw_first_bytes = if first_len < first_chunk.bytes.len() {
		first_chunk.bytes.slice(..first_len)
	} else {
		first_chunk.bytes
	};

	let (first_bytes, metadata_delta, accept_ranges) = if let Some(meta) = apply_flac_metadata {
		let (tagged, delta) = embed_flac_metadata(raw_first_bytes, meta);
		(tagged, delta, false)
	} else {
		(raw_first_bytes, 0, true)
	};

	let remaining_ranges = if first_end < range_end {
		build_chunk_ranges(first_end + 1, range_end, STREAM_CHUNK_SIZE)
	} else {
		Vec::new()
	};

	let urls = std::sync::Arc::new(urls);
	let remaining_stream = stream::iter(remaining_ranges)
		.map(move |(start, end)| {
			let client = client.clone();
			let urls = std::sync::Arc::clone(&urls);
			async move {
				fetch_upstream_hedged(&client, &urls, Some((start, end)), config)
					.await
					.map(|chunk| chunk.bytes)
					.inspect_err(|err| {
						tracing::error!(start, end, error = %err, "Failed to fetch audio chunk");
					})
			}
		})
		.buffered(STREAM_CONCURRENCY);

	let combined_stream = stream::once(std::future::ready(Ok(first_bytes))).chain(remaining_stream);
	let base_length = range_end.saturating_sub(range_start).saturating_add(1);
	let content_length = base_length.saturating_add_signed(metadata_delta);

	Ok(ResolvedBtsStream {
		content_type,
		total_size,
		range_start,
		range_end,
		content_length,
		is_partial,
		accept_ranges,
		stream: Box::pin(combined_stream),
	})
}

fn into_http_body_stream(
	stream: MediaByteStream,
	metrics: Option<(&Metrics, &'static str)>,
) -> std::pin::Pin<
	Box<dyn futures_util::Stream<Item = Result<actix_web::web::Bytes, actix_web::Error>>>,
> {
	let mapped = stream.map_err(chunk_error_to_actix);
	if let Some((metrics, delivery)) = metrics {
		let stream_metrics = metrics.clone();
		let tracked = mapped.inspect_ok(move |bytes| {
			stream_metrics.record_playback_bytes(delivery, bytes.len());
		});
		let active_stream = metrics.start_playback_stream();
		let tracked = Box::pin(tracked);
		Box::pin(stream::unfold(
			(tracked, active_stream),
			|(mut stream, active_stream)| async move {
				stream
					.next()
					.await
					.map(|item| (item, (stream, active_stream)))
			},
		))
	} else {
		Box::pin(mapped)
	}
}

struct MediaResponseOptions<'a> {
	range_header: Option<&'a str>,
	download_title: Option<&'a str>,
	flac_metadata: Option<&'a FlacMetadata>,
	metrics: Option<(&'a Metrics, std::time::Instant)>,
}

async fn build_media_response(
	client: reqwest::Client,
	manifest: ParsedManifest,
	options: MediaResponseOptions<'_>,
	config: ChunkFetchConfig,
) -> HttpResponse {
	match manifest {
		ParsedManifest::Bts { urls, mime_type } => {
			let resolved = match resolve_bts_stream(
				client,
				urls,
				mime_type,
				options.range_header,
				options.flac_metadata,
				config,
			)
			.await
			{
				Ok(resolved) => resolved,
				Err(err_resp) => {
					if let Some((metrics, _)) = options.metrics
						&& err_resp.status().is_server_error()
					{
						metrics.record_playback_outcome("upstream_error");
					}
					return err_resp;
				}
			};

			let body_stream = if let Some((metrics, started_at)) = options.metrics {
				metrics.record_playback_started("proxied", started_at);
				into_http_body_stream(resolved.stream, Some((metrics, "bts")))
			} else {
				into_http_body_stream(resolved.stream, None)
			};

			let mut response = if resolved.is_partial {
				let mut builder = HttpResponse::PartialContent();
				builder.append_header((
					"Content-Range",
					format!(
						"bytes {}-{}/{}",
						resolved.range_start, resolved.range_end, resolved.total_size
					),
				));
				builder
			} else {
				HttpResponse::Ok()
			};

			if let Some(title) = options.download_title {
				response.append_header((
					"Content-Disposition",
					attachment_header(title, &resolved.content_type),
				));
			}

			if resolved.accept_ranges {
				response.append_header(("Accept-Ranges", "bytes"));
			}

			response
				.content_type(resolved.content_type)
				.append_header(("Content-Length", resolved.content_length.to_string()))
				.streaming(body_stream)
		}
		ParsedManifest::Dash {
			urls,
			mime_type,
			remux_flac,
		} => {
			let dash_stream =
				match open_dash_stream(urls, client, config, remux_flac, options.flac_metadata)
					.await
				{
					Ok(stream) => stream,
					Err(err) => {
						tracing::error!(error = %err, "Failed to open DASH stream");
						if let Some((metrics, _)) = options.metrics {
							metrics.record_playback_outcome("upstream_error");
						}
						return HttpResponse::BadGateway().finish();
					}
				};
			let body_stream = if let Some((metrics, started_at)) = options.metrics {
				metrics.record_playback_started("proxied", started_at);
				into_http_body_stream(dash_stream, Some((metrics, "dash")))
			} else {
				into_http_body_stream(dash_stream, None)
			};

			let mut response = HttpResponse::Ok();
			if let Some(title) = options.download_title {
				response
					.append_header(("Content-Disposition", attachment_header(title, &mime_type)));
			}
			response.content_type(mime_type).streaming(body_stream)
		}
	}
}

pub(crate) struct DashManifest {
	pub(crate) mime_type: String,
	pub(crate) codecs: String,
	pub(crate) total_ticks: u64,
	pub(crate) timescale: u64,
	pub(crate) urls: Vec<String>,
}

pub struct DashManifestParser;

impl DashManifestParser {
	pub fn parse(xml: &str) -> Result<DashManifest, String> {
		parse_dash_manifest(xml)
	}
}

async fn open_dash_stream(
	urls: Vec<String>,
	client: reqwest::Client,
	config: ChunkFetchConfig,
	remux_flac: Option<FlacRemux>,
	flac_metadata: Option<&FlacMetadata>,
) -> Result<MediaByteStream, ChunkError> {
	let stream: MediaByteStream = Box::pin(build_dash_chunk_stream(
		urls,
		client,
		STREAM_CONCURRENCY,
		config,
	));
	match remux_flac {
		Some(remux) => remux_mp4_to_flac(stream, remux, flac_metadata).await,
		None => prime_stream(stream).await,
	}
}

async fn remux_mp4_to_flac(
	source: MediaByteStream,
	remux: FlacRemux,
	flac_metadata: Option<&FlacMetadata>,
) -> Result<MediaByteStream, ChunkError> {
	let mut remuxer = Fmp4ToFlacRemuxer {
		duration: Some(remux),
		..Default::default()
	};
	let metadata = flac_metadata.cloned();
	let mut tagged = false;
	let remuxed: MediaByteStream = Box::pin(
		source
			.map(move |chunk| {
				let out = remuxer
					.push(&chunk?)
					.map_err(|()| ChunkError::Network("invalid FLAC-in-MP4 segment".to_string()))?;
				let bytes = actix_web::web::Bytes::from(out);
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

async fn prime_stream(mut stream: MediaByteStream) -> Result<MediaByteStream, ChunkError> {
	let first = stream
		.next()
		.await
		.unwrap_or_else(|| Err(ChunkError::Network("empty DASH stream".to_string())))?;
	Ok(Box::pin(
		stream::once(std::future::ready(Ok(first))).chain(stream),
	))
}

#[derive(Default)]
struct Fmp4ToFlacRemuxer {
	buf: Vec<u8>,
	wrote_header: bool,
	duration: Option<FlacRemux>,
}

impl Fmp4ToFlacRemuxer {
	fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, ()> {
		self.buf.extend_from_slice(chunk);
		let mut out = Vec::new();
		let mut pos = 0usize;

		while pos + 8 <= self.buf.len() {
			let size32 = u32::from_be_bytes(self.buf[pos..pos + 4].try_into().map_err(|_| ())?);
			let fourcc: [u8; 4] = self.buf[pos + 4..pos + 8].try_into().map_err(|_| ())?;
			let (box_len, hdr_len) = match size32 {
				1 => {
					if pos + 16 > self.buf.len() {
						break;
					}
					let ext =
						u64::from_be_bytes(self.buf[pos + 8..pos + 16].try_into().map_err(|_| ())?);
					(usize::try_from(ext).map_err(|_| ())?, 16usize)
				}
				0 => return Err(()),
				n => (n as usize, 8usize),
			};
			if box_len < hdr_len {
				return Err(());
			}
			if box_len > self.buf.len() - pos {
				break;
			}

			let payload = &self.buf[pos + hdr_len..pos + box_len];
			match &fourcc {
				b"moov" if !self.wrote_header => {
					let mut blocks = find_dfla(payload).ok_or(())?.to_vec();
					if let Some(remux) = self.duration {
						patch_total_samples(&mut blocks, remux);
					}
					out.extend_from_slice(b"fLaC");
					out.extend_from_slice(&blocks);
					self.wrote_header = true;
				}
				b"mdat" => {
					if !self.wrote_header {
						return Err(());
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

fn build_dash_chunk_stream(
	urls: Vec<String>,
	client: reqwest::Client,
	concurrency: usize,
	config: ChunkFetchConfig,
) -> impl futures_util::Stream<Item = Result<actix_web::web::Bytes, ChunkError>> {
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
		.buffered(concurrency)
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

pub async fn download(
	req: HttpRequest,
	query: web::Query<DownloadQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
) -> HttpResponse {
	let api = &subsonic_ctx.tidal_api;
	let id = match query.id.parse::<i64>() {
		Ok(i) => i,
		Err(e) => {
			tracing::error!("Failed to parse id: {}", e);
			return HttpResponse::BadRequest().finish();
		}
	};
	struct DownloadItem {
		playback_info: PlaybackInfo,
		title: String,
		track: Option<Track>,
	}

	let playback_infos: Vec<DownloadItem> = if subsonic_ctx.visibility.is_empty() {
		match api.get_stream_url(id).await {
			Ok(info) => {
				let track = api.get_track(id).await.ok();
				let title = track
					.as_ref()
					.map(|t| t.title.clone())
					.filter(|t| !t.is_empty())
					.unwrap_or_else(|| format!("track_{id}"));
				vec![DownloadItem {
					playback_info: info,
					title,
					track,
				}]
			}
			Err(_) => {
				let album = match api.get_album_tracks(id, 500, 0).await {
					Ok(a) => a,
					Err(_) => {
						tracing::error!(id, "failed to fetch album download tracks");
						return HttpResponse::NotFound().finish();
					}
				};

				stream::iter(album.items)
					.map(|track| async move {
						match api.get_stream_url(track.id).await {
							Ok(info) => Some(DownloadItem {
								playback_info: info,
								title: track.title.clone(),
								track: Some(track),
							}),
							Err(_) => None,
						}
					})
					.buffered(15)
					.filter_map(std::future::ready)
					.collect()
					.await
			}
		}
	} else {
		let track = api.get_track(id).await.ok();
		if track
			.as_ref()
			.is_some_and(|track| !subsonic_ctx.visibility.allows_track(track))
		{
			return HttpResponse::NotFound().finish();
		}

		match track {
			Some(track) => match api.get_stream_url(id).await {
				Ok(info) => {
					let title = if track.title.is_empty() {
						format!("track_{id}")
					} else {
						track.title.clone()
					};
					vec![DownloadItem {
						playback_info: info,
						title,
						track: Some(track),
					}]
				}
				Err(error) => {
					tracing::error!(%error, id, "failed to fetch track download URL");
					return HttpResponse::NotFound().finish();
				}
			},
			None => {
				match api.get_album(id).await {
					Ok(album) if subsonic_ctx.visibility.allows_album(&album) => album,
					_ => return HttpResponse::NotFound().finish(),
				};
				let album = match api.get_album_tracks(id, 500, 0).await {
					Ok(a) => a,
					Err(_) => {
						tracing::error!(id, "failed to fetch album download tracks");
						return HttpResponse::NotFound().finish();
					}
				};

				stream::iter(
					album
						.items
						.into_iter()
						.filter(|track| subsonic_ctx.visibility.allows_track(track)),
				)
				.map(|track| async move {
					match api.get_stream_url(track.id).await {
						Ok(info) => Some(DownloadItem {
							playback_info: info,
							title: track.title.clone(),
							track: Some(track),
						}),
						Err(_) => None,
					}
				})
				.buffered(15)
				.filter_map(std::future::ready)
				.collect()
				.await
			}
		}
	};

	if playback_infos.is_empty() {
		return HttpResponse::NotFound().finish();
	}

	let client = STREAM_HTTP_CLIENT.clone();

	if playback_infos.len() == 1 {
		let item = &playback_infos[0];
		if let Ok(manifest) = parse_playback_manifest(&item.playback_info) {
			let range_header = req
				.headers()
				.get(actix_web::http::header::RANGE)
				.and_then(|v| v.to_str().ok());
			let tag_download = match &manifest {
				ParsedManifest::Bts { .. } => range_header.is_none(),
				ParsedManifest::Dash { remux_flac, .. } => remux_flac.is_some(),
			};
			let flac_metadata = match &item.track {
				Some(track) if tag_download => {
					let cover_art = match track.album.cover.as_deref() {
						Some(cover_ref) => fetch_cover_art(&client, cover_ref).await,
						None => None,
					};
					Some(FlacMetadata::from_track(
						track,
						&item.playback_info,
						cover_art,
					))
				}
				_ => None,
			};
			return build_media_response(
				client,
				manifest,
				MediaResponseOptions {
					range_header,
					download_title: Some(item.title.as_str()),
					flac_metadata: flac_metadata.as_ref(),
					metrics: None,
				},
				ChunkFetchConfig::DEFAULT,
			)
			.await;
		}
		return HttpResponse::NotFound().finish();
	}

	let zip_name = playback_infos
		.iter()
		.find_map(|item| {
			item.track
				.as_ref()
				.map(|track| track.album.title.as_str())
				.filter(|title| !title.is_empty())
		})
		.map(sanitize_filename)
		.filter(|name| !name.is_empty())
		.unwrap_or_else(|| format!("album_{id}"));

	let (zip_writer, zip_reader) = tokio::io::duplex(4 * 1024 * 1024);
	let http_stream = ReaderStream::new(zip_reader);

	tokio::spawn(async move {
		let mut zip = ZipFileWriter::with_tokio(zip_writer);

		let unique_covers: Vec<String> = playback_infos
			.iter()
			.filter_map(|item| item.track.as_ref()?.album.cover.clone())
			.collect::<std::collections::HashSet<_>>()
			.into_iter()
			.collect();

		let covers: std::collections::HashMap<String, actix_web::web::Bytes> =
			stream::iter(unique_covers)
				.map(|cover_ref| {
					let client = client.clone();
					async move {
						fetch_cover_art(&client, &cover_ref)
							.await
							.map(|bytes| (cover_ref, bytes))
					}
				})
				.buffered(4)
				.filter_map(std::future::ready)
				.collect()
				.await;

		for (index, item) in playback_infos.into_iter().enumerate() {
			let Ok(manifest) = parse_playback_manifest(&item.playback_info) else {
				continue;
			};

			let safe_title = sanitize_filename_or(&item.title, "track");
			let (content_type, mut track_stream): (String, MediaByteStream) = match manifest {
				ParsedManifest::Bts { urls, mime_type } => {
					let flac_metadata = item.track.as_ref().map(|track| {
						let cover_art = track
							.album
							.cover
							.as_deref()
							.and_then(|cover_ref| covers.get(cover_ref).cloned());
						FlacMetadata::from_track(track, &item.playback_info, cover_art)
					});
					let Ok(resolved) = resolve_bts_stream(
						client.clone(),
						urls,
						mime_type,
						None,
						flac_metadata.as_ref(),
						ChunkFetchConfig::DEFAULT,
					)
					.await
					else {
						continue;
					};
					(resolved.content_type, resolved.stream)
				}
				ParsedManifest::Dash {
					urls,
					mime_type,
					remux_flac,
				} => {
					let flac_metadata =
						item.track
							.as_ref()
							.filter(|_| remux_flac.is_some())
							.map(|track| {
								let cover_art = track
									.album
									.cover
									.as_deref()
									.and_then(|cover_ref| covers.get(cover_ref).cloned());
								FlacMetadata::from_track(track, &item.playback_info, cover_art)
							});
					let Ok(stream) = open_dash_stream(
						urls,
						client.clone(),
						ChunkFetchConfig::DEFAULT,
						remux_flac,
						flac_metadata.as_ref(),
					)
					.await
					else {
						continue;
					};
					(mime_type, stream)
				}
			};

			let filename = format!(
				"{:02} - {}.{}",
				index + 1,
				safe_title,
				content_type_extension(&content_type)
			);
			let entry = ZipEntryBuilder::new(filename.clone().into(), Compression::Stored);

			if let Ok(mut writer) = zip.write_entry_stream(entry).await {
				while let Some(chunk) = track_stream.next().await {
					match chunk {
						Ok(bytes) => {
							if writer.write_all(&bytes).await.is_err() {
								return;
							}
						}
						Err(err) => {
							tracing::error!(
								filename = %filename,
								error = %err,
								"Aborting album zip after upstream track stream error"
							);
							return;
						}
					}
				}
				if writer.close().await.is_err() {
					return;
				}
			}
		}
		let _ = zip.close().await;
	});

	HttpResponse::Ok()
		.content_type("application/zip")
		.append_header((
			"Content-Disposition",
			attachment_header_with_ext(&zip_name, "zip"),
		))
		.streaming(http_stream)
}

pub async fn stream(
	req: HttpRequest,
	query: web::Query<StreamQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	metrics: web::Data<Metrics>,
) -> HttpResponse {
	let startup_started_at = std::time::Instant::now();
	let api = &subsonic_ctx.tidal_api;
	let id = match query.id.parse::<i64>() {
		Ok(i) => i,
		Err(e) => {
			metrics.record_playback_outcome("invalid_track_id");
			tracing::error!("Failed to parse id: {}", e);
			return HttpResponse::NotFound().finish();
		}
	};
	if !subsonic_ctx.visibility.is_empty() {
		let track = match api.get_track(id).await {
			Ok(track) if subsonic_ctx.visibility.allows_track(&track) => track,
			_ => {
				metrics.record_playback_outcome("not_found");
				return HttpResponse::NotFound().finish();
			}
		};
		drop(track);
	}

	let playback_info = match api.get_stream_url(id).await {
		Ok(info) => info,
		Err(e) => {
			metrics.record_playback_outcome("tidal_error");
			tracing::error!("Failed to fetch stream_url: {}", e);
			return HttpResponse::NotFound().finish();
		}
	};

	let manifest = match parse_playback_manifest(&playback_info) {
		Ok(manifest) => manifest,
		Err(ManifestError::Missing) => {
			metrics.record_playback_outcome("missing_manifest");
			tracing::error!("No manifest found in playback info");
			return HttpResponse::NotFound().finish();
		}
		Err(ManifestError::InvalidBase64) => {
			metrics.record_playback_outcome("invalid_manifest");
			tracing::error!("Failed to decode base64 manifest");
			return HttpResponse::NotFound().finish();
		}
		Err(ManifestError::Unsupported) => {
			metrics.record_playback_outcome("unsupported_manifest");
			tracing::error!("Could not extract URL from manifest");
			return HttpResponse::NotFound().finish();
		}
	};

	let range_header = req
		.headers()
		.get(actix_web::http::header::RANGE)
		.and_then(|v| v.to_str().ok());

	build_media_response(
		STREAM_HTTP_CLIENT.clone(),
		manifest,
		MediaResponseOptions {
			range_header,
			download_title: None,
			flac_metadata: None,
			metrics: Some((metrics.get_ref(), startup_started_at)),
		},
		ChunkFetchConfig::DEFAULT,
	)
	.await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetLyricsQuery {
	pub id: Option<String>,
	pub artist: Option<String>,
	pub title: Option<String>,
}

pub async fn get_lyrics(
	query: web::Query<GetLyricsQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let mut track_id = None;

	if let Some(id_str) = &query.id
		&& let Ok(id) = id_str.parse::<i64>()
	{
		track_id = Some(id);
	}

	if track_id.is_none()
		&& let (Some(artist), Some(title)) = (&query.artist, &query.title)
	{
		let search_query = format!("{} {}", artist, title);
		if let Ok(res) = api.search(&search_query, 10, 0).await
			&& let Some(tracks) = res.tracks
			&& let Some(first) = tracks.items.first()
		{
			track_id = Some(first.id);
		}
	}

	let q = query.into_inner();
	let mut subsonic_lyrics = crate::api::subsonic::models::SubsonicLyrics {
		artist: q.artist,
		title: q.title,
		value: "".to_string(),
	};

	if let Some(id) = track_id {
		let allowed = if subsonic_ctx.visibility.is_empty() {
			true
		} else if !subsonic_ctx.visibility.allows_track_id(id) {
			false
		} else {
			api.get_track(id)
				.await
				.is_ok_and(|track| subsonic_ctx.visibility.allows_track(&track))
		};
		if allowed && let Ok(lyrics) = api.get_lyrics(id).await {
			subsonic_lyrics.value = if !lyrics.subtitles.is_empty() {
				lyrics.subtitles
			} else {
				lyrics.lyrics
			};
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(subsonic_lyrics))
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::test;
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

	#[::core::prelude::v1::test]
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

	#[::core::prelude::v1::test]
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

	#[actix_web::test]
	async fn test_remux_mp4_to_flac_tags_and_patches_total_samples() {
		let init = fmp4_init(&streaminfo_blocks(0));
		let source: MediaByteStream = Box::pin(stream::iter(
			[init, fmp4_segment()]
				.into_iter()
				.map(|bytes| Ok(actix_web::web::Bytes::from(bytes))),
		));
		let metadata = FlacMetadata {
			tags: vec![("TITLE", "Song".to_string())],
			cover_art: None,
		};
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

	#[actix_web::test]
	async fn test_remux_mp4_to_flac_fails_before_streaming_on_bad_init() {
		let source: MediaByteStream = Box::pin(stream::iter([Ok(actix_web::web::Bytes::from(
			mp4_box(b"moov", b""),
		))]));
		let remux = FlacRemux {
			ticks: 0,
			timescale: 0,
		};
		assert!(remux_mp4_to_flac(source, remux, None).await.is_err());
	}

	fn dash_playback_info(codecs: &str) -> PlaybackInfo {
		let xml = format!(
			r#"<MPD><Period><AdaptationSet mimeType="audio/mp4" codecs="{codecs}"><Representation><SegmentTemplate timescale="96000" initialization="init.mp4" media="s$Number$.m4s" startNumber="1"><SegmentTimeline><S d="192000" r="1"/><S d="96000"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#
		);
		PlaybackInfo {
			manifest: Some(general_purpose::STANDARD.encode(xml)),
			manifest_mime_type: Some("application/dash+xml".to_string()),
			..Default::default()
		}
	}

	#[::core::prelude::v1::test]
	fn test_parse_playback_manifest_remuxes_only_flac_dash() {
		let Ok(ParsedManifest::Dash {
			mime_type,
			remux_flac,
			..
		}) = parse_playback_manifest(&dash_playback_info("flac"))
		else {
			panic!("expected dash manifest");
		};
		assert_eq!(mime_type, "audio/flac");
		let remux = remux_flac.expect("flac dash should be remuxed");
		assert_eq!(remux.ticks, 480_000);
		assert_eq!(remux.timescale, 96_000);

		let Ok(ParsedManifest::Dash {
			mime_type,
			remux_flac,
			..
		}) = parse_playback_manifest(&dash_playback_info("mp4a.40.2"))
		else {
			panic!("expected dash manifest");
		};
		assert_eq!(mime_type, "audio/mp4");
		assert!(remux_flac.is_none());
	}

	#[actix_web::test]
	async fn test_parse_dash_manifest_template_urls() {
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
		assert_eq!(manifest.urls.len(), 4); // 1 init URL + 3 segment URLs (r=2 means 1 + 2 = 3 segments)
		assert_eq!(manifest.urls[0], "init.mp4");
		assert_eq!(manifest.urls[1], "segment_1.m4s");
		assert_eq!(manifest.urls[2], "segment_2.m4s");
		assert_eq!(manifest.urls[3], "segment_3.m4s");
	}

	#[actix_web::test]
	async fn test_parse_dash_manifest_base_url() {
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

	#[actix_web::test]
	async fn test_parse_dash_manifest_invalid_xml() {
		let result = DashManifestParser::parse("<invalid>xml");
		assert!(result.is_err() || result.unwrap().urls.is_empty());
	}

	#[actix_web::test]
	async fn test_get_cover_art_uuid_transformation() {
		let req = test::TestRequest::get().to_http_request();
		let query = web::Query(GetCoverArtQuery {
			id: "12345678-1234-1234-1234-1234567890ab".to_string(),
		});

		let resp = get_cover_art(query, req).await.respond_to(
			&test::TestRequest::get()
				.uri("/rest/getCoverArt?id=12345678-1234-1234-1234-1234567890ab")
				.to_http_request(),
		);

		assert_eq!(resp.status(), actix_web::http::StatusCode::FOUND);
		assert_eq!(
			resp.headers().get("Location").unwrap(),
			"https://resources.tidal.com/images/12345678/1234/1234/1234/1234567890ab/750x750.jpg"
		);
	}

	#[actix_web::test]
	async fn test_get_cover_art_collage_transformation() {
		let req = test::TestRequest::get().to_http_request();
		let query = web::Query(GetCoverArtQuery {
			id: "COLLAGE:aaaa-bbbb-cccc,dddd-eeee-ffff".to_string(),
		});

		let resp = get_cover_art(query, req).await.respond_to(
			&test::TestRequest::get()
				.uri("/rest/getCoverArt?id=COLLAGE:aaaa-bbbb-cccc,dddd-eeee-ffff")
				.to_http_request(),
		);

		assert_eq!(resp.status(), actix_web::http::StatusCode::FOUND);
		assert_eq!(
			resp.headers().get("Location").unwrap(),
			"https://resources.tidal.com/images/aaaa/bbbb/cccc/750x750.jpg"
		);
	}

	#[actix_web::test]
	async fn test_get_cover_art_allows_tidal_cdn_url() {
		for url in [
			"https://resources.tidal.com/images/aaaa/bbbb/cccc/750x750.jpg",
			"https://images.tidal.com/0/AABBCC/aaaabbbbcccc",
		] {
			let req = test::TestRequest::get().to_http_request();
			let query = web::Query(GetCoverArtQuery {
				id: url.to_string(),
			});

			let resp = get_cover_art(query, req).await.respond_to(
				&test::TestRequest::get()
					.uri("/rest/getCoverArt")
					.to_http_request(),
			);

			assert_eq!(resp.status(), actix_web::http::StatusCode::FOUND);
			assert_eq!(resp.headers().get("Location").unwrap(), url);
		}
	}

	#[actix_web::test]
	async fn test_get_cover_art_rejects_external_urls_and_unknown_schemes() {
		for bad_id in [
			"http://example.com/cover.png",
			"https://evil.example/resources.tidal.com/cover.jpg",
			"https://resources.tidal.com.evil.example/cover.jpg",
			"https://user@resources.tidal.com/images/a.jpg",
			"ftp://resources.tidal.com/images/a.jpg",
			"javascript:alert(1)",
			"COLLAGE:../../etc/passwd",
		] {
			let req = test::TestRequest::get().to_http_request();
			let query = web::Query(GetCoverArtQuery {
				id: bad_id.to_string(),
			});

			let resp = get_cover_art(query, req).await.respond_to(
				&test::TestRequest::get()
					.uri("/rest/getCoverArt")
					.to_http_request(),
			);

			assert_eq!(
				resp.status(),
				actix_web::http::StatusCode::NOT_FOUND,
				"expected 404 for {bad_id}"
			);
		}
	}

	#[actix_web::test]
	async fn test_parse_and_resolve_byte_ranges() {
		assert_eq!(
			parse_range_header("bytes=0-100"),
			Some(ByteRangeRequest::FromTo(0, 100))
		);
		assert_eq!(
			parse_range_header("bytes=500-"),
			Some(ByteRangeRequest::From(500))
		);
		assert_eq!(
			parse_range_header("bytes=-256"),
			Some(ByteRangeRequest::Suffix(256))
		);
		assert_eq!(parse_range_header("bytes=0-10, 20-30"), None);
		assert_eq!(parse_range_header("items=0-10"), None);

		assert_eq!(
			resolve_byte_range(ByteRangeRequest::FromTo(0, 5000), 1000),
			Some((0, 999))
		);
		assert_eq!(
			resolve_byte_range(ByteRangeRequest::FromTo(500, 100), 1000),
			None
		);
		assert_eq!(resolve_byte_range(ByteRangeRequest::From(1000), 1000), None);
		assert_eq!(
			resolve_byte_range(ByteRangeRequest::Suffix(200), 1000),
			Some((800, 999))
		);
		assert_eq!(
			resolve_byte_range(ByteRangeRequest::Suffix(2000), 1000),
			Some((0, 999))
		);
	}

	#[actix_web::test]
	async fn test_parse_content_range() {
		assert_eq!(
			parse_content_range("bytes 0-524287/17007952"),
			Some(ContentRange::Bytes {
				start: 0,
				end: 524287,
				total: Some(17007952),
			})
		);
		assert_eq!(
			parse_content_range("bytes */17007952"),
			Some(ContentRange::Unsatisfied { total: 17007952 })
		);
		assert_eq!(parse_content_range("invalid"), None);
	}

	#[actix_web::test]
	async fn test_build_chunk_ranges() {
		assert_eq!(build_chunk_ranges(0, 9, 4), vec![(0, 3), (4, 7), (8, 9)]);
		assert_eq!(build_chunk_ranges(5, 5, 4), vec![(5, 5)]);
		assert_eq!(build_chunk_ranges(6, 5, 4), Vec::<(u64, u64)>::new());
	}

	#[actix_web::test]
	async fn test_stream_bts_audio_full_range_and_stall_hedging() {
		use actix_web::{App, HttpServer, body::to_bytes};
		use std::sync::Arc;
		use std::sync::atomic::{AtomicUsize, Ordering};

		let total_len = (INITIAL_CHUNK_SIZE + STREAM_CHUNK_SIZE + 1234) as usize;
		let payload = Arc::new(
			(0..total_len)
				.map(|i| ((i * 31 + 7) % 251) as u8)
				.collect::<Vec<u8>>(),
		);
		let hits = Arc::new(AtomicUsize::new(0));

		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let addr = listener.local_addr().unwrap();

		let server_payload = Arc::clone(&payload);
		let server_hits = Arc::clone(&hits);
		let server = HttpServer::new(move || {
			let payload = Arc::clone(&server_payload);
			let hits = Arc::clone(&server_hits);
			App::new().route(
				"/track.flac",
				web::get().to(move |req: HttpRequest| {
					let payload = Arc::clone(&payload);
					let hits = Arc::clone(&hits);
					async move {
						let n = hits.fetch_add(1, Ordering::SeqCst);
						if n == 0 {
							tokio::time::sleep(Duration::from_millis(500)).await;
						} else if n == 2 {
							return HttpResponse::InternalServerError().finish();
						}

						let total = payload.len() as u64;
						let range_hdr = req
							.headers()
							.get(actix_web::http::header::RANGE)
							.and_then(|v| v.to_str().ok());
						if let Some(raw) = range_hdr {
							let Some(parsed) = parse_range_header(raw) else {
								return HttpResponse::RangeNotSatisfiable().finish();
							};
							let Some((start, end)) = resolve_byte_range(parsed, total) else {
								return HttpResponse::RangeNotSatisfiable()
									.append_header(("Content-Range", format!("bytes */{total}")))
									.finish();
							};
							let slice = payload[start as usize..=end as usize].to_vec();
							return HttpResponse::PartialContent()
								.content_type("audio/flac")
								.append_header((
									"Content-Range",
									format!("bytes {start}-{end}/{total}"),
								))
								.body(slice);
						}

						HttpResponse::Ok()
							.content_type("audio/flac")
							.body(payload.as_ref().clone())
					}
				}),
			)
		})
		.listen(listener)
		.unwrap()
		.run();
		let handle = server.handle();
		let server_task = tokio::spawn(server);

		let url = format!("http://{addr}/track.flac");
		let metrics = Metrics::new(false).unwrap();
		let client = STREAM_HTTP_CLIENT.clone();
		let config = ChunkFetchConfig {
			initial_hedge_delay: Duration::from_millis(50),
			hedge_delay: Duration::from_millis(50),
			retry_base_delay: Duration::from_millis(10),
			attempt_timeout: Duration::from_secs(2),
		};

		let resp = build_media_response(
			client.clone(),
			ParsedManifest::Bts {
				urls: vec![url.clone()],
				mime_type: None,
			},
			MediaResponseOptions {
				range_header: None,
				download_title: None,
				flac_metadata: None,
				metrics: Some((&metrics, std::time::Instant::now())),
			},
			config,
		)
		.await;
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
		assert_eq!(resp.headers().get("Accept-Ranges").unwrap(), "bytes");
		assert_eq!(
			resp.headers().get("Content-Length").unwrap(),
			&total_len.to_string()
		);
		let body = to_bytes(resp.into_body()).await.unwrap();
		assert_eq!(body.as_ref(), payload.as_slice());

		let resp = build_media_response(
			client.clone(),
			ParsedManifest::Bts {
				urls: vec![url.clone()],
				mime_type: None,
			},
			MediaResponseOptions {
				range_header: Some("bytes=100-599"),
				download_title: Some("my:track"),
				flac_metadata: None,
				metrics: None,
			},
			config,
		)
		.await;
		assert_eq!(resp.status(), actix_web::http::StatusCode::PARTIAL_CONTENT);
		assert_eq!(
			resp.headers().get("Content-Range").unwrap(),
			&format!("bytes 100-599/{total_len}")
		);
		assert_eq!(
			resp.headers().get("Content-Disposition").unwrap(),
			"attachment; filename=\"my_track.flac\""
		);
		let body = to_bytes(resp.into_body()).await.unwrap();
		assert_eq!(body.as_ref(), &payload[100..=599]);

		let resp = build_media_response(
			client.clone(),
			ParsedManifest::Bts {
				urls: vec![url.clone()],
				mime_type: None,
			},
			MediaResponseOptions {
				range_header: Some("bytes=-256"),
				download_title: None,
				flac_metadata: None,
				metrics: Some((&metrics, std::time::Instant::now())),
			},
			config,
		)
		.await;
		assert_eq!(resp.status(), actix_web::http::StatusCode::PARTIAL_CONTENT);
		let body = to_bytes(resp.into_body()).await.unwrap();
		assert_eq!(body.as_ref(), &payload[total_len - 256..]);

		let resp = build_media_response(
			client.clone(),
			ParsedManifest::Bts {
				urls: vec![url.clone()],
				mime_type: None,
			},
			MediaResponseOptions {
				range_header: Some(&format!("bytes={total_len}-")),
				download_title: None,
				flac_metadata: None,
				metrics: Some((&metrics, std::time::Instant::now())),
			},
			config,
		)
		.await;
		assert_eq!(
			resp.status(),
			actix_web::http::StatusCode::RANGE_NOT_SATISFIABLE
		);

		let resp = build_media_response(
			client.clone(),
			ParsedManifest::Bts {
				urls: vec![url.clone()],
				mime_type: None,
			},
			MediaResponseOptions {
				range_header: Some("bytes=0-10, 20-30"),
				download_title: None,
				flac_metadata: None,
				metrics: None,
			},
			config,
		)
		.await;
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
		let body = to_bytes(resp.into_body()).await.unwrap();
		assert_eq!(body.as_ref(), payload.as_slice());

		let resp = build_media_response(
			client,
			ParsedManifest::Dash {
				urls: vec![url],
				mime_type: "audio/mp4".to_string(),
				remux_flac: None,
			},
			MediaResponseOptions {
				range_header: None,
				download_title: Some("dash/track"),
				flac_metadata: None,
				metrics: Some((&metrics, std::time::Instant::now())),
			},
			config,
		)
		.await;
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
		assert_eq!(
			resp.headers().get("Content-Disposition").unwrap(),
			"attachment; filename=\"dash_track.m4a\""
		);
		let body = to_bytes(resp.into_body()).await.unwrap();
		assert_eq!(body.as_ref(), payload.as_slice());

		handle.stop(true).await;
		let _ = server_task.await;
	}

	#[actix_web::test]
	async fn test_embed_flac_metadata_preserves_audio_and_injects_blocks() {
		let mut raw = Vec::new();
		raw.extend_from_slice(b"fLaC");
		raw.extend_from_slice(&[0x00, 0x00, 0x00, 34]);
		raw.extend_from_slice(&[0x11; 34]);
		raw.extend_from_slice(&[0x83, 0x00, 0x00, 18]);
		raw.extend_from_slice(&[0x22; 18]);
		let audio_frames = b"\xff\xf8audio_payload_bytes";
		raw.extend_from_slice(audio_frames);

		let track = Track {
			id: 1,
			title: "Test Song".to_string(),
			track_number: 3,
			volume_number: 1,
			artist: crate::tidal::models::Artist {
				id: 10,
				name: "Main Artist".to_string(),
				..Default::default()
			},
			album: crate::tidal::models::Album {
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
		let meta = FlacMetadata::from_track(
			&track,
			&info,
			Some(actix_web::web::Bytes::from_static(b"\xff\xd8\xff\xe0jpeg")),
		);

		let (tagged, delta) = embed_flac_metadata(actix_web::web::Bytes::from(raw.clone()), &meta);
		assert_eq!(tagged.len() as i64 - raw.len() as i64, delta);
		assert!(tagged.starts_with(b"fLaC"));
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

		let non_flac = actix_web::web::Bytes::from_static(b"not a flac file");
		let (untouched, zero_delta) = embed_flac_metadata(non_flac.clone(), &meta);
		assert_eq!(untouched, non_flac);
		assert_eq!(zero_delta, 0);
	}

	#[actix_web::test]
	async fn test_rank_addrs_by_rtt_prefers_reachable_listener() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let accept_task = tokio::spawn(async move {
			let _ = listener.accept().await;
		});

		let unreachable: std::net::SocketAddr = "192.0.2.1:0".parse().unwrap();
		let reachable: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
		let ranked = rank_addrs_by_rtt(
			vec![unreachable, reachable],
			port,
			Duration::from_millis(150),
		)
		.await;

		assert_eq!(ranked.len(), 2);
		assert_eq!(ranked[0].ip(), reachable.ip());
		assert_eq!(ranked[1].ip(), unreachable.ip());

		let _ = accept_task.await;
	}

	#[actix_web::test]
	async fn test_attachment_header_handles_unicode_and_control_chars() {
		assert_eq!(
			attachment_header("my:track\r\n", "audio/flac"),
			"attachment; filename=\"my_track__.flac\""
		);
		assert_eq!(
			attachment_header("   ...   ", "audio/flac"),
			"attachment; filename=\"track.flac\""
		);
		assert_eq!(
			attachment_header_with_ext("", "zip"),
			"attachment; filename=\"album.zip\""
		);
		let unicode = attachment_header_with_ext("Café", "zip");
		assert_eq!(
			unicode,
			"attachment; filename=\"Caf_.zip\"; filename*=UTF-8''Caf%C3%A9.zip"
		);
		assert!(actix_web::http::header::HeaderValue::from_str(&unicode).is_ok());
		assert!(build_picture_payload(b"<html>not an image</html>").is_none());
		assert!(
			fetch_upstream_hedged(&STREAM_HTTP_CLIENT, &[], None, ChunkFetchConfig::DEFAULT)
				.await
				.is_err()
		);
	}
}
