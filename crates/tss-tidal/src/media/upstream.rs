use std::io::Write as _;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{self, Stream, StreamExt};

use super::gate::MediaGuard;
use super::tagging::mp4::{self, Mp4PrefixLayout};
use super::tagging::{AudioFormat, TrackMetadata, split_flac_metadata};

pub const INITIAL_CHUNK_SIZE: u64 = 512 * 1024;
pub const STREAM_CHUNK_SIZE: u64 = 1024 * 1024;
pub const STREAM_CONCURRENCY: usize = 4;
pub const MAX_IN_MEMORY_MP4_TAG_BYTES: u64 = 64 * 1024 * 1024;
const INLINE_MP4_PREFIX_TAG_THRESHOLD: usize = 256 * 1024;
const INITIAL_HEDGE_DELAY: Duration = Duration::from_millis(800);
const CHUNK_HEDGE_DELAY: Duration = Duration::from_millis(1500);
const CHUNK_RETRY_BASE_DELAY: Duration = Duration::from_millis(150);
const CHUNK_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(6);
const CHUNK_MAX_ATTEMPTS: usize = 4;
const DNS_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const DNS_CACHE_TTL: Duration = Duration::from_secs(300);

struct ArcAddrsIter {
	addrs: Arc<[std::net::SocketAddr]>,
	index: usize,
}

impl ArcAddrsIter {
	fn new(addrs: Arc<[std::net::SocketAddr]>) -> Self {
		Self { addrs, index: 0 }
	}
}

impl Iterator for ArcAddrsIter {
	type Item = std::net::SocketAddr;

	fn next(&mut self) -> Option<Self::Item> {
		let addr = *self.addrs.get(self.index)?;
		self.index += 1;
		Some(addr)
	}

	fn size_hint(&self) -> (usize, Option<usize>) {
		let rem = self.addrs.len().saturating_sub(self.index);
		(rem, Some(rem))
	}
}

pub struct RttRankedResolver {
	cache: moka::future::Cache<String, Arc<[std::net::SocketAddr]>>,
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
		Box::pin(async move {
			let host = name.as_str();
			if let Some(addrs) = cache.get(host).await {
				let iter: reqwest::dns::Addrs = Box::new(ArcAddrsIter::new(addrs));
				return Ok(iter);
			}

			let addrs = cache
				.try_get_with(host.to_string(), async {
					let mut seen = std::collections::HashSet::new();
					let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, 443))
						.await?
						.filter(|addr| seen.insert(addr.ip()))
						.collect();
					let ranked = rank_addrs_by_rtt(resolved, 443, DNS_PROBE_TIMEOUT).await;
					tracing::debug!(host = %host, addrs = ?ranked, "ranked DNS addresses by RTT");
					Ok::<_, std::io::Error>(Arc::<[std::net::SocketAddr]>::from(ranked))
				})
				.await
				.map_err(|err| -> Box<dyn std::error::Error + Send + Sync> {
					Box::new(std::io::Error::other(err.to_string()))
				})?;

			let iter: reqwest::dns::Addrs = Box::new(ArcAddrsIter::new(addrs));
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

fn chunk_ranges_iter(start: u64, end: u64, chunk_size: u64) -> impl Iterator<Item = (u64, u64)> {
	let mut pos = start;
	let mut done = start > end || chunk_size == 0;
	std::iter::from_fn(move || {
		if done || pos > end {
			done = true;
			return None;
		}
		let chunk_end = pos.saturating_add(chunk_size - 1).min(end);
		let range = (pos, chunk_end);
		if chunk_end == u64::MAX || chunk_end >= end {
			done = true;
		} else {
			pos = chunk_end + 1;
		}
		Some(range)
	})
}

pub fn build_chunk_ranges(start: u64, end: u64, chunk_size: u64) -> Vec<(u64, u64)> {
	if start > end || chunk_size == 0 {
		return Vec::new();
	}
	let count = (end - start) / chunk_size + 1;
	let mut ranges = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
	ranges.extend(chunk_ranges_iter(start, end, chunk_size));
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
	#[error("upstream rate limited, retry after {0} seconds")]
	RateLimitAfter(u64),
	#[error("media downloads paused during cooldown")]
	Cooldown,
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
				status.is_server_error() || *status == reqwest::StatusCode::REQUEST_TIMEOUT
			}
			Self::RangeNotSatisfiable(_)
			| Self::InvalidUpstream(_)
			| Self::RateLimitAfter(_)
			| Self::Cooldown => false,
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

fn format_range_header(start: u64, end: u64) -> Option<reqwest::header::HeaderValue> {
	let mut buf = [0u8; 64];
	let mut cursor = std::io::Cursor::new(&mut buf[..]);
	write!(cursor, "bytes={start}-{end}").ok()?;
	let len = cursor.position() as usize;
	reqwest::header::HeaderValue::from_bytes(&buf[..len]).ok()
}

pub async fn fetch_upstream_once(
	client: &reqwest::Client,
	url: &str,
	range: Option<(u64, u64)>,
	timeout: Duration,
) -> Result<UpstreamResponse, ChunkError> {
	fetch_upstream_once_inner(client, url, range, timeout, true).await
}

pub(crate) async fn fetch_upstream_once_bytes(
	client: &reqwest::Client,
	url: &str,
	range: Option<(u64, u64)>,
	timeout: Duration,
) -> Result<UpstreamResponse, ChunkError> {
	fetch_upstream_once_inner(client, url, range, timeout, false).await
}

async fn fetch_upstream_once_inner(
	client: &reqwest::Client,
	url: &str,
	range: Option<(u64, u64)>,
	timeout: Duration,
	capture_content_type: bool,
) -> Result<UpstreamResponse, ChunkError> {
	let fut = async {
		let mut req = client.get(url);
		if let Some((start, end)) = range
			&& let Some(val) = format_range_header(start, end)
		{
			req = req.header(reqwest::header::RANGE, val);
		}

		let res = req
			.send()
			.await
			.map_err(|e| ChunkError::Network(e.to_string()))?;

		let status = res.status();
		if status == reqwest::StatusCode::TOO_MANY_REQUESTS
			&& let Some(delay) = crate::session::parse_retry_after(res.headers())
		{
			return Err(ChunkError::RateLimitAfter(delay.as_secs()));
		}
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

		let content_type = if capture_content_type {
			res.headers()
				.get(reqwest::header::CONTENT_TYPE)
				.and_then(|v| v.to_str().ok())
				.map(str::to_string)
		} else {
			None
		};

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
	fetch_upstream_hedged_inner(client, urls, range, config, true).await
}

pub(crate) async fn fetch_upstream_hedged_bytes(
	client: &reqwest::Client,
	urls: &[String],
	range: Option<(u64, u64)>,
	config: ChunkFetchConfig,
) -> Result<UpstreamResponse, ChunkError> {
	fetch_upstream_hedged_inner(client, urls, range, config, false).await
}

async fn fetch_upstream_hedged_inner(
	client: &reqwest::Client,
	urls: &[String],
	range: Option<(u64, u64)>,
	config: ChunkFetchConfig,
	capture_content_type: bool,
) -> Result<UpstreamResponse, ChunkError> {
	if urls.is_empty() {
		return Err(ChunkError::Network("no upstream URLs".to_string()));
	}

	let mut last_err = None;
	for attempt in 0..CHUNK_MAX_ATTEMPTS {
		let primary_url = &urls[attempt % urls.len()];
		let hedge_url = &urls[(attempt + 1) % urls.len()];

		let primary = fetch_upstream_once_inner(
			client,
			primary_url,
			range,
			config.attempt_timeout,
			capture_content_type,
		);
		tokio::pin!(primary);

		let res = tokio::select! {
			r = &mut primary => r,
			_ = tokio::time::sleep(config.hedge_delay) => {
				tracing::debug!(attempt, ?range, "hedging slow upstream fetch");
				let hedge = fetch_upstream_once_inner(
					client,
					hedge_url,
					range,
					config.attempt_timeout,
					capture_content_type,
				);
				tokio::pin!(hedge);
				let (first, other) = tokio::select! {
					r = &mut primary => (r, hedge),
					r = &mut hedge => (r, primary),
				};
				match first {
					Ok(_) | Err(ChunkError::RateLimitAfter(_))
					| Err(ChunkError::UpstreamStatus(reqwest::StatusCode::TOO_MANY_REQUESTS)) => first,
					Err(_) => other.await,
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
	resolve_bts_inner(
		client,
		urls,
		fallback_mime,
		range,
		metadata,
		config,
		MediaGuard::default(),
	)
	.await
}

pub(super) async fn resolve_bts_inner(
	client: reqwest::Client,
	urls: Vec<String>,
	fallback_mime: Option<String>,
	range: Option<ByteRangeRequest>,
	metadata: Option<&TrackMetadata>,
	config: ChunkFetchConfig,
	guard: MediaGuard,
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
			let probe = match guard
				.run(fetch_upstream_hedged(
					&client,
					&urls,
					Some((0, 0)),
					initial_config,
				))
				.await
			{
				Ok(chunk) => chunk,
				Err(err @ ChunkError::RangeNotSatisfiable(_)) => return Err(err),
				Err(err) => {
					tracing::error!(error = %err, "Failed to probe upstream audio length");
					return Err(err);
				}
			};
			if !probe.partial {
				let total_len = probe.bytes.len() as u64;
				let Some((start, end)) =
					resolve_byte_range(ByteRangeRequest::Suffix(len), total_len)
				else {
					return Err(ChunkError::RangeNotSatisfiable(Some(total_len)));
				};
				let content_type = probe
					.content_type
					.or(fallback_mime)
					.unwrap_or_else(|| "audio/flac".to_string());
				let slice = probe.bytes.slice((start as usize)..=(end as usize));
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

	let first_chunk = match guard
		.run(fetch_upstream_hedged(
			&client,
			&urls,
			Some((probe_start, probe_end)),
			initial_config,
		))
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
		let (pieces, content_length, accept_ranges): ([Option<Bytes>; 2], u64, bool) =
			match (active_metadata, tag_format) {
				(Some(meta), Some(AudioFormat::Flac)) => {
					let (head, tail, _) = split_flac_metadata(first_chunk.bytes, meta);
					let len = head.len() as u64 + tail.as_ref().map_or(0, |t| t.len() as u64);
					([Some(head), tail], len, false)
				}
				(Some(meta), Some(AudioFormat::Mp4)) => {
					if let Mp4PrefixLayout::MoovReady { moov_end } =
						mp4::inspect_mp4_prefix(&first_chunk.bytes)
						&& (moov_end as u64) <= MAX_IN_MEMORY_MP4_TAG_BYTES
						&& mp4::has_top_level_mdat_after(&first_chunk.bytes, moov_end) == Ok(true)
					{
						match tag_mp4_prefix_bytes(first_chunk.bytes, moov_end, meta).await? {
							Ok((head, tail, _)) => {
								let len =
									head.len() as u64 + tail.as_ref().map_or(0, |t| t.len() as u64);
								([Some(head), tail], len, false)
							}
							Err((raw, err)) => {
								tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
								let len = raw.len() as u64;
								([Some(raw), None], len, true)
							}
						}
					} else if (first_chunk.bytes.len() as u64) <= MAX_IN_MEMORY_MP4_TAG_BYTES {
						let raw = first_chunk.bytes;
						let extra_hint = mp4::estimated_tag_overhead(meta);
						let mut buf = Vec::with_capacity(raw.len().saturating_add(extra_hint));
						buf.extend_from_slice(&raw);
						drop(raw);
						let userdata = mp4::build_mp4_userdata(meta);
						let (bytes, accept_ranges) = match tokio::task::spawn_blocking(move || {
							mp4::tag_vec_with_userdata(buf, &userdata, extra_hint)
						})
						.await
						{
							Ok(Ok(tagged)) => (Bytes::from(tagged), false),
							Ok(Err((raw_buf, err))) => {
								tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
								(Bytes::from(raw_buf), true)
							}
							Err(err) => {
								return Err(ChunkError::Network(format!(
									"MP4 tagging task failed: {err}"
								)));
							}
						};
						let len = bytes.len() as u64;
						([Some(bytes), None], len, accept_ranges)
					} else {
						let len = first_chunk.bytes.len() as u64;
						([Some(first_chunk.bytes), None], len, true)
					}
				}
				_ => {
					let len = first_chunk.bytes.len() as u64;
					([Some(first_chunk.bytes), None], len, true)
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
			stream: Box::pin(stream::iter(pieces.into_iter().flatten().map(Ok))),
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

	let has_remaining = first_end < range_end;
	let remaining_iter = if has_remaining {
		Some(chunk_ranges_iter(
			first_end + 1,
			range_end,
			STREAM_CHUNK_SIZE,
		))
	} else {
		None
	};

	let urls = Arc::new(urls);
	let remaining_stream: MediaByteStream = Box::pin(
		stream::iter(remaining_iter.into_iter().flatten())
			.map(move |(start, end)| {
				let client = client.clone();
				let urls = Arc::clone(&urls);
				let guard = guard.clone();
				async move {
					guard
						.run(fetch_upstream_hedged_bytes(
							&client,
							&urls,
							Some((start, end)),
							config,
						))
						.await
						.map(|chunk| chunk.bytes)
						.inspect_err(|err| {
							tracing::error!(start, end, error = %err, "Failed to fetch audio chunk");
						})
				}
			})
			.buffered(STREAM_CONCURRENCY),
	);

	let base_length = range_end.saturating_sub(range_start).saturating_add(1);

	if let Some(meta) = active_metadata
		&& tag_format == Some(AudioFormat::Mp4)
	{
		let (stream, content_length, accept_ranges) = resolve_partial_bts_mp4_stream(
			raw_first_bytes,
			remaining_stream,
			!has_remaining,
			total_size,
			base_length,
			meta,
		)
		.await?;
		return Ok(ResolvedBtsStream {
			content_type,
			total_size,
			range_start,
			range_end,
			content_length,
			is_partial,
			accept_ranges,
			stream,
		});
	}

	let (first_pieces, metadata_delta, accept_ranges): ([Option<Bytes>; 2], i64, bool) =
		match (active_metadata, tag_format) {
			(Some(meta), Some(AudioFormat::Flac)) => {
				let (head, tail, delta) = split_flac_metadata(raw_first_bytes, meta);
				([Some(head), tail], delta, false)
			}
			_ => ([Some(raw_first_bytes), None], 0, true),
		};

	let combined_stream =
		stream::iter(first_pieces.into_iter().flatten().map(Ok)).chain(remaining_stream);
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

async fn tag_mp4_prefix_bytes(
	chunk: Bytes,
	moov_end: usize,
	meta: &TrackMetadata,
) -> Result<Result<(Bytes, Option<Bytes>, i64), (Bytes, String)>, ChunkError> {
	if moov_end > INLINE_MP4_PREFIX_TAG_THRESHOLD {
		let prefix = chunk.slice(..moov_end);
		let userdata = mp4::build_mp4_userdata(meta);
		let extra_hint = mp4::estimated_tag_overhead(meta);
		match tokio::task::spawn_blocking(move || {
			mp4::tag_moov_prefix_with_userdata(&prefix, &userdata, extra_hint)
		})
		.await
		{
			Ok(Ok(tagged)) => {
				let delta = tagged.len() as i64 - moov_end as i64;
				let tail = (moov_end < chunk.len()).then(|| chunk.slice(moov_end..));
				Ok(Ok((Bytes::from(tagged), tail, delta)))
			}
			Ok(Err(err)) => Ok(Err((chunk, err.to_string()))),
			Err(err) => Err(ChunkError::Network(format!(
				"MP4 tagging task failed: {err}"
			))),
		}
	} else {
		Ok(mp4::split_mp4_prefix(chunk, moov_end, meta)
			.map_err(|(raw, err)| (raw, err.to_string())))
	}
}

async fn resolve_partial_bts_mp4_stream(
	raw_first_bytes: Bytes,
	mut remaining_stream: MediaByteStream,
	complete_in_first: bool,
	total_size: u64,
	base_length: u64,
	meta: &TrackMetadata,
) -> Result<(MediaByteStream, u64, bool), ChunkError> {
	let initial_layout = mp4::inspect_mp4_prefix(&raw_first_bytes);
	if let Mp4PrefixLayout::MoovReady { moov_end } = initial_layout
		&& (moov_end as u64) <= MAX_IN_MEMORY_MP4_TAG_BYTES
		&& (!complete_in_first
			|| mp4::has_top_level_mdat_after(&raw_first_bytes, moov_end) == Ok(true))
	{
		return match tag_mp4_prefix_bytes(raw_first_bytes, moov_end, meta).await? {
			Ok((head, tail, delta)) => {
				let pieces = [Some(head), tail];
				let combined =
					stream::iter(pieces.into_iter().flatten().map(Ok)).chain(remaining_stream);
				Ok((
					Box::pin(combined),
					base_length.saturating_add_signed(delta),
					false,
				))
			}
			Err((raw, err)) => {
				tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
				let combined = stream::once(std::future::ready(Ok(raw))).chain(remaining_stream);
				Ok((Box::pin(combined), base_length, true))
			}
		};
	}

	if matches!(initial_layout, Mp4PrefixLayout::Unsupported) {
		let combined =
			stream::once(std::future::ready(Ok(raw_first_bytes))).chain(remaining_stream);
		return Ok((Box::pin(combined), base_length, true));
	}

	if matches!(initial_layout, Mp4PrefixLayout::MdatBeforeMoov) {
		if total_size > MAX_IN_MEMORY_MP4_TAG_BYTES {
			let combined =
				stream::once(std::future::ready(Ok(raw_first_bytes))).chain(remaining_stream);
			return Ok((Box::pin(combined), base_length, true));
		}
		let extra_hint = mp4::estimated_tag_overhead(meta);
		let mut buf = Vec::with_capacity((total_size as usize).saturating_add(extra_hint));
		buf.extend_from_slice(&raw_first_bytes);
		drop(raw_first_bytes);
		while let Some(chunk) = remaining_stream.next().await {
			buf.extend_from_slice(&chunk?);
		}
		let userdata = mp4::build_mp4_userdata(meta);
		let (bytes, accept_ranges) = match tokio::task::spawn_blocking(move || {
			mp4::tag_vec_with_userdata(buf, &userdata, extra_hint)
		})
		.await
		{
			Ok(Ok(tagged)) => (Bytes::from(tagged), false),
			Ok(Err((raw, err))) => {
				tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
				(Bytes::from(raw), true)
			}
			Err(err) => {
				return Err(ChunkError::Network(format!(
					"MP4 tagging task failed: {err}"
				)));
			}
		};
		let content_length = bytes.len() as u64;
		return Ok((
			Box::pin(stream::once(std::future::ready(Ok(bytes)))),
			content_length,
			accept_ranges,
		));
	}

	// Mp4PrefixLayout::NeedMoreBytes: accumulate only until `moov` finishes (or fallback).
	let mut buffered_len = raw_first_bytes.len();
	let mut chunks = vec![raw_first_bytes];
	let mut layout = initial_layout;

	while let Some(chunk) = remaining_stream.next().await {
		let chunk = chunk?;
		buffered_len = buffered_len.saturating_add(chunk.len());
		chunks.push(chunk);

		if matches!(layout, Mp4PrefixLayout::NeedMoreBytes) {
			layout = mp4::inspect_chunks_mp4_prefix(&chunks, buffered_len);
			if let Mp4PrefixLayout::MoovReady { moov_end } = layout
				&& (moov_end as u64) <= MAX_IN_MEMORY_MP4_TAG_BYTES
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
					Ok(head) => {
						let delta = head.len() as i64 - moov_end as i64;
						let combined = stream::once(std::future::ready(Ok(Bytes::from(head))))
							.chain(stream::iter(tail_chunks.into_iter().map(Ok)))
							.chain(remaining_stream);
						Ok((
							Box::pin(combined),
							base_length.saturating_add_signed(delta),
							false,
						))
					}
					Err((raw_prefix, err)) => {
						tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
						let combined =
							stream::once(std::future::ready(Ok(Bytes::from(raw_prefix))))
								.chain(stream::iter(tail_chunks.into_iter().map(Ok)))
								.chain(remaining_stream);
						Ok((Box::pin(combined), base_length, true))
					}
				};
			} else if matches!(layout, Mp4PrefixLayout::Unsupported)
				|| (matches!(layout, Mp4PrefixLayout::MdatBeforeMoov)
					&& total_size > MAX_IN_MEMORY_MP4_TAG_BYTES)
			{
				let combined = stream::iter(chunks.into_iter().map(Ok)).chain(remaining_stream);
				return Ok((Box::pin(combined), base_length, true));
			}
		}

		if buffered_len as u64 > MAX_IN_MEMORY_MP4_TAG_BYTES {
			let combined = stream::iter(chunks.into_iter().map(Ok)).chain(remaining_stream);
			return Ok((Box::pin(combined), base_length, true));
		}
	}

	let extra_hint = mp4::estimated_tag_overhead(meta);
	let mut buf = Vec::with_capacity(buffered_len.saturating_add(extra_hint));
	for chunk in chunks {
		buf.extend_from_slice(&chunk);
	}
	let userdata = mp4::build_mp4_userdata(meta);
	let (bytes, accept_ranges) = match tokio::task::spawn_blocking(move || {
		mp4::tag_vec_with_userdata(buf, &userdata, extra_hint)
	})
	.await
	{
		Ok(Ok(tagged)) => (Bytes::from(tagged), false),
		Ok(Err((raw, err))) => {
			tracing::warn!(error = %err, "Failed to tag M4A download; serving untagged");
			(Bytes::from(raw), true)
		}
		Err(err) => {
			return Err(ChunkError::Network(format!(
				"MP4 tagging task failed: {err}"
			)));
		}
	};
	let content_length = bytes.len() as u64;
	Ok((
		Box::pin(stream::once(std::future::ready(Ok(bytes)))),
		content_length,
		accept_ranges,
	))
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
	async fn media_rate_limit_is_returned_on_first_attempt() {
		use crate::session::test_http::{MockResponse, MockServer};
		use std::sync::atomic::{AtomicUsize, Ordering};

		let hits = Arc::new(AtomicUsize::new(0));
		let count = Arc::clone(&hits);
		let server = MockServer::start(move |_| {
			count.fetch_add(1, Ordering::SeqCst);
			async { MockResponse::json(429, "") }
		})
		.await;
		let client = reqwest::Client::builder().no_proxy().build().unwrap();
		let urls = [server.base_url.clone()];
		let config = ChunkFetchConfig {
			retry_base_delay: Duration::ZERO,
			..ChunkFetchConfig::DEFAULT
		};
		for (index, range) in [Some((0, 511)), Some((512, 1023)), None]
			.into_iter()
			.enumerate()
		{
			let result = fetch_upstream_hedged(&client, &urls, range, config).await;
			assert!(matches!(
				result,
				Err(ChunkError::UpstreamStatus(
					reqwest::StatusCode::TOO_MANY_REQUESTS
				))
			));
			assert_eq!(hits.load(Ordering::SeqCst), index + 1);
		}
		assert!(
			ChunkError::UpstreamStatus(reqwest::StatusCode::SERVICE_UNAVAILABLE).is_retryable()
		);
		assert!(ChunkError::UpstreamStatus(reqwest::StatusCode::REQUEST_TIMEOUT).is_retryable());
	}

	#[tokio::test]
	async fn either_rate_limited_response_stops_a_hedged_fetch() {
		use crate::session::test_http::{MockResponse, MockServer};
		let client = reqwest::Client::builder().no_proxy().build().unwrap();
		for limited in ["primary", "hedge"] {
			let barrier = Arc::new(tokio::sync::Barrier::new(2));
			let server = MockServer::start(move |req| {
				let barrier = Arc::clone(&barrier);
				async move {
					barrier.wait().await;
					if req.path.ends_with(limited) {
						MockResponse::json(429, "")
					} else {
						std::future::pending().await
					}
				}
			})
			.await;
			let urls = ["primary", "hedge"].map(|name| format!("{}/{name}", server.base_url));
			let config = ChunkFetchConfig {
				hedge_delay: Duration::from_millis(10),
				..ChunkFetchConfig::DEFAULT
			};
			let result = tokio::time::timeout(
				Duration::from_secs(2),
				fetch_upstream_hedged_bytes(&client, &urls, None, config),
			)
			.await;
			assert!(matches!(
				result,
				Ok(Err(ChunkError::UpstreamStatus(
					reqwest::StatusCode::TOO_MANY_REQUESTS
				)))
			));
		}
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

	#[test]
	fn test_arc_addrs_iter_and_format_range_header() {
		let a: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();
		let b: std::net::SocketAddr = "127.0.0.2:443".parse().unwrap();
		let mut iter = ArcAddrsIter::new(Arc::from([a, b]));
		assert_eq!(iter.size_hint(), (2, Some(2)));
		assert_eq!(iter.next(), Some(a));
		assert_eq!(iter.size_hint(), (1, Some(1)));
		assert_eq!(iter.next(), Some(b));
		assert_eq!(iter.size_hint(), (0, Some(0)));
		assert_eq!(iter.next(), None);

		assert_eq!(
			format_range_header(0, 524_287).unwrap().to_str().unwrap(),
			"bytes=0-524287"
		);
		assert_eq!(
			format_range_header(0, u64::MAX).unwrap().to_str().unwrap(),
			format!("bytes=0-{}", u64::MAX)
		);
	}

	#[tokio::test]
	async fn test_resolve_bts_stream_suffix_reuses_non_partial_response() {
		use futures_util::stream::TryStreamExt;
		use std::sync::atomic::{AtomicUsize, Ordering};
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
		let hits = Arc::new(AtomicUsize::new(0));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();

		let server_hits = Arc::clone(&hits);
		let server = tokio::spawn(async move {
			if let Ok((mut socket, _)) = listener.accept().await {
				server_hits.fetch_add(1, Ordering::SeqCst);
				let mut req_buf = [0u8; 1024];
				let _ = socket.read(&mut req_buf).await;
				let header = format!(
					"HTTP/1.1 200 OK\r\nContent-Type: audio/flac\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
					payload.len()
				);
				let _ = socket.write_all(header.as_bytes()).await;
				let _ = socket.write_all(payload).await;
			}
		});

		let url = format!("http://{addr}/track.flac");
		let resolved = resolve_bts_stream(
			reqwest::Client::builder().http1_only().build().unwrap(),
			vec![url],
			None,
			Some(ByteRangeRequest::Suffix(10)),
			None,
			ChunkFetchConfig::DEFAULT,
		)
		.await
		.unwrap();

		assert!(resolved.is_partial);
		assert_eq!(resolved.content_length, 10);
		assert_eq!(resolved.total_size, payload.len() as u64);
		let body: Vec<u8> = resolved
			.stream
			.try_collect::<Vec<_>>()
			.await
			.unwrap()
			.concat();
		assert_eq!(body, &payload[payload.len() - 10..]);
		assert_eq!(hits.load(Ordering::SeqCst), 1);

		let _ = server.await;
	}

	#[tokio::test]
	async fn test_resolve_bts_stream_fast_start_mp4_streams_without_full_buffering() {
		use futures_util::stream::TryStreamExt;
		use std::sync::atomic::{AtomicUsize, Ordering};
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
		let mdat_payload = vec![0x5Au8; (INITIAL_CHUNK_SIZE as usize) + 64 * 1024];
		let mdat = mp4_box(b"mdat", &mdat_payload);
		let full_file = Arc::new([ftyp, moov, mdat].concat());

		let hits = Arc::new(AtomicUsize::new(0));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();

		let server_file = Arc::clone(&full_file);
		let server_hits = Arc::clone(&hits);
		let server = tokio::spawn(async move {
			for _ in 0..2 {
				let Ok((mut socket, _)) = listener.accept().await else {
					break;
				};
				let file = Arc::clone(&server_file);
				let hits = Arc::clone(&server_hits);
				tokio::spawn(async move {
					hits.fetch_add(1, Ordering::SeqCst);
					let mut req_buf = [0u8; 2048];
					let n = socket.read(&mut req_buf).await.unwrap_or(0);
					let req_str = String::from_utf8_lossy(&req_buf[..n]);
					let range_line = req_str
						.lines()
						.find(|l| l.to_ascii_lowercase().starts_with("range:"))
						.unwrap_or("");
					let spec = range_line
						.split_once("bytes=")
						.map(|(_, s)| s.trim())
						.unwrap_or("0-0");
					let (s, e) = spec.split_once('-').unwrap();
					let start: usize = s.parse().unwrap();
					let end: usize = e.parse::<usize>().unwrap().min(file.len() - 1);
					let slice = &file[start..=end];
					let header = format!(
						"HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mp4\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
						file.len(),
						slice.len()
					);
					let _ = socket.write_all(header.as_bytes()).await;
					let _ = socket.write_all(slice).await;
				});
			}
		});

		let meta = TrackMetadata {
			title: Some("Fast Start BTS M4A".to_string()),
			artists: vec!["BTS Artist".to_string()],
			..Default::default()
		};

		let url = format!("http://{addr}/track.m4a");
		let resolved = resolve_bts_stream(
			reqwest::Client::builder().http1_only().build().unwrap(),
			vec![url],
			Some("audio/mp4".to_string()),
			None,
			Some(&meta),
			ChunkFetchConfig::DEFAULT,
		)
		.await
		.unwrap();

		// Only the initial chunk should have been fetched before returning the stream!
		assert_eq!(hits.load(Ordering::SeqCst), 1);
		assert!(!resolved.accept_ranges);

		let expected_len = resolved.content_length;
		let body: Vec<u8> = resolved
			.stream
			.try_collect::<Vec<_>>()
			.await
			.unwrap()
			.concat();
		assert_eq!(body.len() as u64, expected_len);
		assert_eq!(hits.load(Ordering::SeqCst), 2);

		let expected = mp4::tag_bytes(Bytes::from(full_file.as_ref().clone()), &meta).unwrap();
		assert_eq!(body, expected.as_ref());

		let _ = server.await;
	}
}
