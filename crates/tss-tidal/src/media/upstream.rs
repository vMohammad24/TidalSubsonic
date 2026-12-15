use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{self, Stream, StreamExt};

use super::tagging::{AudioFormat, TrackMetadata, mp4, split_flac_metadata};

pub const INITIAL_CHUNK_SIZE: u64 = 512 * 1024;
pub const STREAM_CHUNK_SIZE: u64 = 1024 * 1024;
pub const STREAM_CONCURRENCY: usize = 4;
pub const MAX_IN_MEMORY_MP4_TAG_BYTES: u64 = 64 * 1024 * 1024;
const INITIAL_HEDGE_DELAY: Duration = Duration::from_millis(800);
const CHUNK_HEDGE_DELAY: Duration = Duration::from_millis(1500);
const CHUNK_RETRY_BASE_DELAY: Duration = Duration::from_millis(150);
const CHUNK_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(6);
const CHUNK_MAX_ATTEMPTS: usize = 4;
const DNS_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const DNS_CACHE_TTL: Duration = Duration::from_secs(300);

pub struct RttRankedResolver {
	cache: moka::future::Cache<String, Arc<Vec<std::net::SocketAddr>>>,
}

impl RttRankedResolver {
	pub fn new() -> Self {
		Self {
			cache: moka::future::Cache::builder()
				.max_capacity(256)
				.time_to_live(DNS_CACHE_TTL)
				.build(),
		}
	}
}

impl Default for RttRankedResolver {
	fn default() -> Self {
		Self::new()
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
					Ok::<_, std::io::Error>(Arc::new(ranked))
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

pub fn build_media_client() -> reqwest::Client {
	let builder = reqwest::Client::builder()
		.http1_only()
		.dns_resolver(Arc::new(RttRankedResolver::new()))
		.connect_timeout(Duration::from_secs(4))
		.pool_idle_timeout(Duration::from_secs(30))
		.pool_max_idle_per_host(8);

	#[cfg(debug_assertions)]
	let builder = builder.danger_accept_invalid_certs(true);

	builder.build().unwrap_or_default()
}

static DEFAULT_MEDIA_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(build_media_client);

pub fn default_media_client() -> reqwest::Client {
	DEFAULT_MEDIA_CLIENT.clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRangeRequest {
	FromTo(u64, u64),
	From(u64),
	Suffix(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentRange {
	Bytes {
		start: u64,
		end: u64,
		total: Option<u64>,
	},
	Unsatisfied {
		total: u64,
	},
}

pub fn resolve_byte_range(range: ByteRangeRequest, total_size: u64) -> Option<(u64, u64)> {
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

pub fn parse_content_range(header: &str) -> Option<ContentRange> {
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

pub fn build_chunk_ranges(start: u64, end: u64, chunk_size: u64) -> Vec<(u64, u64)> {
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

#[derive(Debug, thiserror::Error)]
pub enum ChunkError {
	#[error("network error: {0}")]
	Network(String),
	#[error("chunk fetch timed out")]
	Timeout,
	#[error("upstream status {0}")]
	UpstreamStatus(reqwest::StatusCode),
	#[error("range not satisfiable ({0:?})")]
	RangeNotSatisfiable(Option<u64>),
	#[error("truncated chunk: expected {expected} bytes, got {actual}")]
	Truncated { expected: u64, actual: u64 },
	#[error("invalid upstream response: {0}")]
	InvalidUpstream(&'static str),
}

impl ChunkError {
	pub fn is_retryable(&self) -> bool {
		match self {
			Self::Network(_) | Self::Timeout | Self::Truncated { .. } => true,
			Self::UpstreamStatus(status) => {
				status.is_server_error()
					|| *status == reqwest::StatusCode::TOO_MANY_REQUESTS
					|| *status == reqwest::StatusCode::REQUEST_TIMEOUT
			}
			Self::RangeNotSatisfiable(_) | Self::InvalidUpstream(_) => false,
		}
	}
}

pub type MediaByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ChunkError>> + Send>>;

pub struct UpstreamResponse {
	pub bytes: Bytes,
	pub content_type: Option<String>,
	pub partial: bool,
	pub start: u64,
	pub end: u64,
	pub total_size: Option<u64>,
}

pub async fn fetch_upstream_once(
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
pub struct ChunkFetchConfig {
	pub initial_hedge_delay: Duration,
	pub hedge_delay: Duration,
	pub retry_base_delay: Duration,
	pub attempt_timeout: Duration,
}

impl ChunkFetchConfig {
	pub const DEFAULT: Self = Self {
		initial_hedge_delay: INITIAL_HEDGE_DELAY,
		hedge_delay: CHUNK_HEDGE_DELAY,
		retry_base_delay: CHUNK_RETRY_BASE_DELAY,
		attempt_timeout: CHUNK_ATTEMPT_TIMEOUT,
	};

	pub fn for_initial(self) -> Self {
		Self {
			hedge_delay: self.initial_hedge_delay,
			..self
		}
	}
}

impl Default for ChunkFetchConfig {
	fn default() -> Self {
		Self::DEFAULT
	}
}

pub async fn fetch_upstream_hedged(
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

pub struct ResolvedBtsStream {
	pub content_type: String,
	pub total_size: u64,
	pub range_start: u64,
	pub range_end: u64,
	pub content_length: u64,
	pub is_partial: bool,
	pub accept_ranges: bool,
	pub stream: MediaByteStream,
}

pub async fn resolve_bts_stream(
	client: reqwest::Client,
	urls: Vec<String>,
	fallback_mime: Option<String>,
	range: Option<ByteRangeRequest>,
	metadata: Option<&TrackMetadata>,
	config: ChunkFetchConfig,
) -> Result<ResolvedBtsStream, ChunkError> {
	let initial_config = config.for_initial();
	let (probe_start, probe_end, requested_range) = match range {
		None => (0, INITIAL_CHUNK_SIZE - 1, None),
		Some(ByteRangeRequest::From(start)) => (
			start,
			start.saturating_add(INITIAL_CHUNK_SIZE - 1),
			Some(ByteRangeRequest::From(start)),
		),
		Some(ByteRangeRequest::FromTo(start, end)) => {
			if start > end {
				return Err(ChunkError::RangeNotSatisfiable(None));
			}
			(
				start,
				end.min(start.saturating_add(INITIAL_CHUNK_SIZE - 1)),
				Some(ByteRangeRequest::FromTo(start, end)),
			)
		}
		Some(ByteRangeRequest::Suffix(len)) => {
			if len == 0 {
				return Err(ChunkError::RangeNotSatisfiable(None));
			}
			let probe =
				match fetch_upstream_hedged(&client, &urls, Some((0, 0)), initial_config).await {
					Ok(chunk) => chunk,
					Err(err @ ChunkError::RangeNotSatisfiable(_)) => return Err(err),
					Err(err) => {
						tracing::error!(error = %err, "Failed to probe upstream audio length");
						return Err(err);
					}
				};
			let Some(total) = probe.total_size else {
				return Err(ChunkError::InvalidUpstream("missing total size"));
			};
			let Some((start, end)) = resolve_byte_range(ByteRangeRequest::Suffix(len), total)
			else {
				return Err(ChunkError::RangeNotSatisfiable(Some(total)));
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
		Err(err @ ChunkError::RangeNotSatisfiable(_)) => return Err(err),
		Err(err) => {
			tracing::error!(error = %err, "Failed to fetch initial audio chunk");
			return Err(err);
		}
	};

	let content_type = first_chunk
		.content_type
		.or(fallback_mime)
		.unwrap_or_else(|| "audio/flac".to_string());

	let active_metadata = metadata.filter(|m| requested_range.is_none() && !m.is_empty());
	let tag_format = active_metadata.and_then(|_| AudioFormat::from_content_type(&content_type));

	if !first_chunk.partial {
		let total_len = first_chunk.bytes.len() as u64;
		if let Some(req_range) = requested_range {
			let Some((start, end)) = resolve_byte_range(req_range, total_len) else {
				return Err(ChunkError::RangeNotSatisfiable(Some(total_len)));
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
		let (pieces, content_length, accept_ranges) = match (active_metadata, tag_format) {
			(Some(meta), Some(AudioFormat::Flac)) => {
				let (head, tail, _) = split_flac_metadata(first_chunk.bytes, meta);
				let len = head.len() as u64 + tail.as_ref().map_or(0, |t| t.len() as u64);
				let pieces = match tail {
					Some(tail) => vec![head, tail],
					None => vec![head],
				};
				(pieces, len, false)
			}
			(Some(meta), Some(AudioFormat::Mp4))
				if (first_chunk.bytes.len() as u64) <= MAX_IN_MEMORY_MP4_TAG_BYTES =>
			{
				let (bytes, accept_ranges) = match mp4::tag_vec(Vec::from(first_chunk.bytes), meta)
				{
					Ok(tagged) => (Bytes::from(tagged), false),
					Err((raw, err)) => {
						tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
						(Bytes::from(raw), true)
					}
				};
				let len = bytes.len() as u64;
				(vec![bytes], len, accept_ranges)
			}
			_ => {
				let len = first_chunk.bytes.len() as u64;
				(vec![first_chunk.bytes], len, true)
			}
		};
		return Ok(ResolvedBtsStream {
			content_type,
			total_size: content_length,
			range_start: 0,
			range_end: content_length.saturating_sub(1),
			content_length,
			is_partial: false,
			accept_ranges,
			stream: Box::pin(stream::iter(pieces.into_iter().map(Ok))),
		});
	}

	let Some(total_size) = first_chunk.total_size else {
		return Err(ChunkError::InvalidUpstream("missing total size"));
	};

	let (range_start, range_end, is_partial) = match requested_range {
		Some(req_range) => match resolve_byte_range(req_range, total_size) {
			Some((start, end)) => (start, end, true),
			None => return Err(ChunkError::RangeNotSatisfiable(Some(total_size))),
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
		return Err(ChunkError::InvalidUpstream("mismatched Content-Range"));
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

	let remaining_ranges = if first_end < range_end {
		build_chunk_ranges(first_end + 1, range_end, STREAM_CHUNK_SIZE)
	} else {
		Vec::new()
	};

	let urls = Arc::new(urls);
	let mut remaining_stream = stream::iter(remaining_ranges)
		.map(move |(start, end)| {
			let client = client.clone();
			let urls = Arc::clone(&urls);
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

	if let Some(meta) = active_metadata
		&& tag_format == Some(AudioFormat::Mp4)
		&& total_size <= MAX_IN_MEMORY_MP4_TAG_BYTES
	{
		let mut buf = Vec::with_capacity(total_size as usize);
		buf.extend_from_slice(&raw_first_bytes);
		while let Some(chunk) = remaining_stream.next().await {
			buf.extend_from_slice(&chunk?);
		}
		let (bytes, accept_ranges) = match mp4::tag_vec(buf, meta) {
			Ok(tagged) => (Bytes::from(tagged), false),
			Err((raw, err)) => {
				tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
				(Bytes::from(raw), true)
			}
		};
		let content_length = bytes.len() as u64;
		return Ok(ResolvedBtsStream {
			content_type,
			total_size,
			range_start,
			range_end,
			content_length,
			is_partial,
			accept_ranges,
			stream: Box::pin(stream::once(std::future::ready(Ok(bytes)))),
		});
	}

	let (first_pieces, metadata_delta, accept_ranges) = match (active_metadata, tag_format) {
		(Some(meta), Some(AudioFormat::Flac)) => {
			let (head, tail, delta) = split_flac_metadata(raw_first_bytes, meta);
			let pieces = match tail {
				Some(tail) => vec![head, tail],
				None => vec![head],
			};
			(pieces, delta, false)
		}
		_ => (vec![raw_first_bytes], 0, true),
	};

	let combined_stream = stream::iter(first_pieces.into_iter().map(Ok)).chain(remaining_stream);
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_resolve_byte_range() {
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

	#[test]
	fn test_parse_content_range() {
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

	#[test]
	fn test_build_chunk_ranges() {
		assert_eq!(build_chunk_ranges(0, 9, 4), vec![(0, 3), (4, 7), (8, 9)]);
		assert_eq!(build_chunk_ranges(5, 5, 4), vec![(5, 5)]);
		assert_eq!(build_chunk_ranges(6, 5, 4), Vec::<(u64, u64)>::new());
	}

	#[tokio::test]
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

	#[tokio::test]
	async fn test_fetch_upstream_hedged_rejects_empty_urls() {
		assert!(
			fetch_upstream_hedged(
				&default_media_client(),
				&[],
				None,
				ChunkFetchConfig::DEFAULT
			)
			.await
			.is_err()
		);
	}
}
