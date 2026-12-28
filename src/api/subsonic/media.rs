use crate::api::subsonic::mapping::PlaybackProbe;
use crate::api::subsonic::models::{
	LyricsLine, LyricsList, LyricsText, StructuredLyrics, SubsonicResponseWrapper,
};
use crate::api::subsonic::response::SubsonicResponder;
use crate::metrics::{ActivePlaybackStream, Metrics};
use crate::tidal::api::{TRACK_CACHE, TidalApi};
use crate::tidal::error::TidalError;
use crate::tidal::media::{
	ByteRangeRequest, Bytes, ChunkError, ChunkFetchConfig, CoverArtSize, ManifestError,
	MediaByteStream, ParsedManifest, TrackMetadata, content_type_extension, default_media_client,
	fetch_cover_art, open_dash_stream, open_manifest_stream, parse_playback_manifest,
	resolve_bts_stream, resolve_tidal_cover_art_url, sanitize_filename, sanitize_filename_or,
};
use crate::tidal::models::{Album, Lyrics, PlaybackInfo, Quality, Track};
use crate::util::http_client::QsQuery;
use actix_web::http::header;
use actix_web::{HttpMessage, HttpRequest, HttpResponse, Responder, web};
use async_zip::tokio::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use futures_util::AsyncWriteExt;
use futures_util::stream::{self, Stream, StreamExt};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio_util::io::ReaderStream;

const ZIP_DUPLEX_CAPACITY: usize = 256 * 1024;
const ZIP_READER_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Deserialize)]
pub struct GetCoverArtQuery {
	pub id: String,
	pub size: Option<u32>,
}

fn resolve_cover_art_size(size: Option<u32>) -> CoverArtSize {
	match size {
		None | Some(0) => CoverArtSize::Medium,
		Some(1..=160) => CoverArtSize::Thumbnail,
		Some(161..=320) => CoverArtSize::Small,
		Some(321..=750) => CoverArtSize::Medium,
		Some(751..) => CoverArtSize::Large,
	}
}

fn cover_lookup<T>(result: Result<T, TidalError>) -> Result<Option<T>, TidalError> {
	match result {
		Ok(value) => Ok(Some(value)),
		Err(TidalError::ResourceNotFound(..)) => Ok(None),
		Err(error) => Err(error),
	}
}

async fn catalog_cover_url(
	ctx: &super::middleware::SubsonicContext,
	id: i64,
	size: CoverArtSize,
) -> Result<Option<String>, TidalError> {
	if id <= 0 {
		return Ok(None);
	}
	let api = &ctx.tidal_api;
	let resolve = |reference: &str| resolve_tidal_cover_art_url(reference, size);
	if let Some(track) = cover_lookup(api.get_track_arc(id).await)? {
		if !ctx.visibility.allows_track(&track) {
			return Ok(None);
		}
		if let Some(url) = track.album.cover.as_deref().and_then(resolve) {
			return Ok(Some(url));
		}
	}
	let album = api.get_album_arc(id);
	let confirmed = tokio::sync::Notify::new();
	let artist = api.get_artist_arc_when(id, confirmed.notified());
	let allowed = ctx.visibility.allows_artist_id(id);
	tokio::pin!(album, artist);
	let (album, early) = tokio::select! {
		biased;
		result = &mut album => (result, None),
		result = &mut artist, if allowed => (album.await, Some(result)),
	};
	if let Some(album) = cover_lookup(album)? {
		if !ctx.visibility.allows_album(&album) {
			return Ok(None);
		}
		if let Some(url) = album.cover.as_deref().and_then(resolve) {
			return Ok(Some(url));
		}
	}
	if !allowed {
		return Ok(None);
	}
	let artist = match early {
		Some(result) => result,
		None => {
			confirmed.notify_one();
			artist.await
		}
	};
	Ok(cover_lookup(artist)?
		.filter(|artist| ctx.visibility.allows_artist(artist))
		.and_then(|artist| {
			artist
				.picture
				.as_deref()
				.or(artist.selected_album_cover_fallback.as_deref())
				.and_then(resolve)
		}))
}

pub async fn get_cover_art(query: QsQuery<GetCoverArtQuery>, req: HttpRequest) -> impl Responder {
	let id = query.id.trim();
	let size = resolve_cover_art_size(query.size);
	let url = if let Ok(id) = id.parse::<i64>() {
		let Some(ctx) = req
			.extensions()
			.get::<super::middleware::SubsonicContext>()
			.cloned()
		else {
			return HttpResponse::NotFound().finish();
		};
		match catalog_cover_url(&ctx, id, size).await {
			Ok(url) => url,
			Err(TidalError::RateLimitAfter(seconds)) => {
				return media_error_to_response(ChunkError::RateLimitAfter(seconds));
			}
			Err(TidalError::RateLimit) => return HttpResponse::TooManyRequests().finish(),
			Err(_) => return HttpResponse::BadGateway().finish(),
		}
	} else {
		resolve_tidal_cover_art_url(id, size)
	};
	match url {
		Some(url) => HttpResponse::Found()
			.insert_header((header::LOCATION, url))
			.finish(),
		None => HttpResponse::NotFound().finish(),
	}
}

#[derive(Deserialize)]
pub struct StreamQuery {
	pub id: String,
	#[serde(rename = "maxBitRate")]
	pub max_bit_rate: Option<u32>,
	pub format: Option<String>,
}

fn resolve_stream_quality(max_bit_rate: Option<u32>, format: Option<&str>) -> Quality {
	if format.is_some_and(|f| f.trim().eq_ignore_ascii_case("raw")) {
		return Quality::HiRes;
	}
	match max_bit_rate {
		Some(1..=96) => Quality::Low,
		Some(97..=320) => Quality::High,
		Some(321..=1411) => Quality::Lossless,
		None | Some(0) | Some(1412..) => Quality::HiRes,
	}
}

#[derive(Deserialize)]
pub struct DownloadQuery {
	pub id: String,
}

fn track_disc_number(track: &Track) -> Option<u32> {
	let raw = track
		.disc_number
		.filter(|n| *n > 0)
		.unwrap_or(track.volume_number);
	u32::try_from(raw).ok().filter(|n| *n > 0)
}

fn format_zip_track_filename(
	track: Option<&Track>,
	index: usize,
	safe_title: &str,
	ext: &str,
	multi_disc: bool,
	used_names: &mut HashSet<String>,
) -> String {
	let track_num = track
		.and_then(|t| u32::try_from(t.track_number).ok().filter(|n| *n > 0))
		.unwrap_or((index + 1) as u32);
	let disc_num = track.and_then(track_disc_number).unwrap_or(1);

	let mut candidate = String::with_capacity(safe_title.len() + ext.len() + 16);
	if multi_disc || disc_num > 1 {
		let _ = write!(candidate, "D{disc_num:02}-{track_num:02} - {safe_title}");
	} else {
		let _ = write!(candidate, "{track_num:02} - {safe_title}");
	}
	let stem_len = candidate.len();
	candidate.push('.');
	candidate.push_str(ext);
	if used_names.insert(candidate.to_ascii_lowercase()) {
		return candidate;
	}

	let mut suffix = 2usize;
	loop {
		candidate.truncate(stem_len);
		let _ = write!(candidate, " ({suffix}).{ext}");
		if used_names.insert(candidate.to_ascii_lowercase()) {
			return candidate;
		}
		suffix += 1;
	}
}

fn parse_lrc_timestamp(tag: &str) -> Option<u64> {
	let (min_str, rest) = tag.split_once(':')?;
	if min_str.is_empty() || !min_str.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let minutes = min_str.parse::<u64>().ok()?;

	let (sec_str, frac_opt) = match rest.split_once('.').or_else(|| rest.split_once(':')) {
		Some((sec, frac)) => (sec, Some(frac)),
		None => (rest, None),
	};
	if sec_str.is_empty() || sec_str.len() > 2 || !sec_str.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let seconds = sec_str.parse::<u64>().ok()?;
	if seconds >= 60 {
		return None;
	}

	let millis = match frac_opt {
		None => 0,
		Some(frac) => {
			if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
				return None;
			}
			match frac.len() {
				1 => frac.parse::<u64>().ok()? * 100,
				2 => frac.parse::<u64>().ok()? * 10,
				3 => frac.parse::<u64>().ok()?,
				_ => frac[..3].parse::<u64>().ok()?,
			}
		}
	};

	minutes
		.checked_mul(60)?
		.checked_add(seconds)?
		.checked_mul(1000)?
		.checked_add(millis)
}

fn is_lrc_metadata_line(line: &str) -> bool {
	let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
		return false;
	};
	let Some((tag, _)) = inner.split_once(':') else {
		return false;
	};
	let tag = tag.trim();
	["ar", "ti", "al", "au", "by", "re", "ve", "length", "offset"]
		.iter()
		.any(|known| tag.eq_ignore_ascii_case(known))
}

fn parse_lrc_entries(subtitles: &str) -> (Vec<(Option<u64>, &str)>, bool, bool) {
	let mut entries = Vec::new();
	let mut timestamps = Vec::new();
	let cleaned = subtitles.trim_start_matches('\u{feff}');
	let mut any_timed = false;
	let mut all_timed = true;
	let mut timed_sorted = true;
	let mut last_ts: Option<u64> = None;

	for raw_line in cleaned.lines() {
		let mut rest = raw_line.trim();
		if rest.is_empty() {
			continue;
		}

		timestamps.clear();
		while let Some(after_open) = rest.strip_prefix('[') {
			let Some((tag, after_close)) = after_open.split_once(']') else {
				break;
			};
			if let Some(ms) = parse_lrc_timestamp(tag.trim()) {
				timestamps.push(ms);
				rest = after_close;
			} else {
				break;
			}
		}

		if !timestamps.is_empty() {
			any_timed = true;
			let text = rest.trim();
			for &ts in &timestamps {
				if let Some(prev) = last_ts
					&& ts < prev
				{
					timed_sorted = false;
				}
				last_ts = Some(ts);
				entries.push((Some(ts), text));
			}
		} else if !is_lrc_metadata_line(rest) {
			all_timed = false;
			entries.push((None, rest));
		}
	}

	(entries, any_timed && all_timed, timed_sorted)
}

fn ordered_lrc_entries(subtitles: &str) -> Vec<(Option<u64>, &str)> {
	let (mut entries, all_timed, timed_sorted) = parse_lrc_entries(subtitles);
	if all_timed && !timed_sorted {
		entries.sort_by_key(|(ts, _)| *ts);
	}
	entries
}

fn plain_lyrics(source: Arc<Lyrics>) -> LyricsText {
	if !source
		.lyrics
		.trim_start_matches('\u{feff}')
		.trim()
		.is_empty()
	{
		return LyricsText::Cached(source);
	}

	let mut text = String::with_capacity(source.subtitles.len());
	for (index, (_, line)) in ordered_lrc_entries(&source.subtitles)
		.into_iter()
		.enumerate()
	{
		if index > 0 {
			text.push('\n');
		}
		text.push_str(line);
	}
	LyricsText::Plain(text)
}

#[cfg(test)]
fn parse_lrc_lines(subtitles: &str) -> Vec<(Option<u64>, String)> {
	ordered_lrc_entries(subtitles)
		.into_iter()
		.map(|(ts, text)| (ts, text.to_string()))
		.collect()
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

fn attachment_header_with_ext(title: &str, ext: &str) -> String {
	let fallback = if ext == "zip" { "album" } else { "track" };
	let sanitized = sanitize_filename_or(title, fallback);
	if sanitized.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
		return format!("attachment; filename=\"{sanitized}.{ext}\"");
	}
	let mut ascii_raw = String::with_capacity(sanitized.len());
	for c in sanitized.chars() {
		if c.is_ascii_graphic() || c == ' ' {
			ascii_raw.push(c);
		} else {
			ascii_raw.push('_');
		}
	}
	let ascii_fallback = ascii_raw.trim().trim_matches('.').trim();
	let ascii_name = if ascii_fallback.is_empty() {
		fallback
	} else {
		ascii_fallback
	};
	format!(
		"attachment; filename=\"{ascii_name}.{ext}\"; filename*=UTF-8''{}.{ext}",
		urlencoding::encode(&sanitized)
	)
}

fn attachment_header(title: &str, content_type: &str) -> String {
	attachment_header_with_ext(title, content_type_extension(content_type))
}

fn chunk_error_to_actix(err: ChunkError) -> actix_web::Error {
	match err {
		ChunkError::Timeout => actix_web::error::ErrorGatewayTimeout("upstream media timeout"),
		_ => actix_web::error::ErrorBadGateway("upstream media error"),
	}
}

fn media_error_to_response(err: ChunkError) -> HttpResponse {
	match err {
		ChunkError::RateLimitAfter(seconds) => HttpResponse::TooManyRequests()
			.insert_header((header::RETRY_AFTER, seconds.to_string()))
			.finish(),
		ChunkError::UpstreamStatus(reqwest::StatusCode::TOO_MANY_REQUESTS)
		| ChunkError::Cooldown => HttpResponse::TooManyRequests().finish(),
		ChunkError::RangeNotSatisfiable(total) => {
			let mut resp = HttpResponse::RangeNotSatisfiable();
			if let Some(total) = total {
				resp.append_header((header::CONTENT_RANGE, format!("bytes */{total}")));
			}
			resp.finish()
		}
		_ => HttpResponse::BadGateway().finish(),
	}
}

struct HttpMediaStream {
	probe: Option<PlaybackProbe>,
	inner: MediaByteStream,
	metrics: Option<(Arc<Metrics>, &'static str, ActivePlaybackStream)>,
}

impl Stream for HttpMediaStream {
	type Item = Result<actix_web::web::Bytes, actix_web::Error>;

	fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		match self.inner.as_mut().poll_next(cx) {
			Poll::Ready(Some(Ok(bytes))) => {
				if let Some(probe) = self.probe.take() {
					probe.record(&bytes);
				}
				if let Some((metrics, delivery, _)) = &self.metrics {
					metrics.record_playback_bytes(delivery, bytes.len());
				}
				Poll::Ready(Some(Ok(bytes)))
			}
			Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(chunk_error_to_actix(err)))),
			Poll::Ready(None) => Poll::Ready(None),
			Poll::Pending => Poll::Pending,
		}
	}
}

fn into_http_body_stream(
	stream: MediaByteStream,
	metrics: Option<(Arc<Metrics>, &'static str)>,
) -> HttpMediaStream {
	let tracked = metrics.map(|(metrics, delivery)| {
		let active = metrics.start_playback_stream();
		(metrics, delivery, active)
	});
	HttpMediaStream {
		probe: None,
		inner: stream,
		metrics: tracked,
	}
}

struct MediaResponseOptions<'a> {
	probe: Option<PlaybackProbe>,
	range_header: Option<&'a str>,
	download_title: Option<&'a str>,
	metadata: Option<&'a TrackMetadata>,
	metrics: Option<(Arc<Metrics>, std::time::Instant)>,
}

async fn build_media_response(
	client: reqwest::Client,
	manifest: ParsedManifest,
	options: MediaResponseOptions<'_>,
	config: ChunkFetchConfig,
) -> HttpResponse {
	match manifest {
		ParsedManifest::Bts { urls, mime_type } => {
			let parsed_range = options.range_header.and_then(parse_range_header);
			let resolved = match resolve_bts_stream(
				client,
				urls,
				mime_type,
				parsed_range,
				options.metadata,
				config,
			)
			.await
			{
				Ok(resolved) => resolved,
				Err(err) => {
					let err_resp = media_error_to_response(err);
					if let Some((metrics, _)) = options.metrics
						&& (err_resp.status().is_server_error()
							|| err_resp.status() == actix_web::http::StatusCode::TOO_MANY_REQUESTS)
					{
						metrics.record_playback_outcome("upstream_error");
					}
					return err_resp;
				}
			};

			let mut body_stream = if let Some((metrics, started_at)) = options.metrics {
				metrics.record_playback_started("proxied", started_at);
				into_http_body_stream(resolved.stream, Some((metrics, "bts")))
			} else {
				into_http_body_stream(resolved.stream, None)
			};

			if let Some(probe) = options.probe {
				let size = options.metadata.is_none().then_some(resolved.total_size);
				let probe = probe.with_stream(&resolved.content_type, size);
				if resolved.range_start == 0 {
					body_stream.probe = Some(probe);
				} else {
					probe.record(&[]);
				}
			}

			let mut response = if resolved.is_partial {
				let mut builder = HttpResponse::PartialContent();
				builder.append_header((
					header::CONTENT_RANGE,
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
					header::CONTENT_DISPOSITION,
					attachment_header(title, &resolved.content_type),
				));
			}

			if resolved.accept_ranges {
				response.append_header((header::ACCEPT_RANGES, "bytes"));
			}

			response
				.content_type(resolved.content_type)
				.append_header((
					header::CONTENT_LENGTH,
					header::HeaderValue::from(resolved.content_length),
				))
				.streaming(body_stream)
		}
		ParsedManifest::Dash {
			urls,
			mime_type,
			remux_flac,
		} => {
			let dash_stream =
				match open_dash_stream(urls, client, config, remux_flac, options.metadata).await {
					Ok(stream) => stream,
					Err(err) => {
						tracing::error!(error = %err, "Failed to open DASH stream");
						if let Some((metrics, _)) = options.metrics {
							metrics.record_playback_outcome("upstream_error");
						}
						return media_error_to_response(err);
					}
				};
			let mut body_stream = if let Some((metrics, started_at)) = options.metrics {
				metrics.record_playback_started("proxied", started_at);
				into_http_body_stream(dash_stream, Some((metrics, "dash")))
			} else {
				into_http_body_stream(dash_stream, None)
			};

			body_stream.probe = options
				.probe
				.map(|probe| probe.with_stream(&mime_type, None));
			let mut response = HttpResponse::Ok();
			if let Some(title) = options.download_title {
				response.append_header((
					header::CONTENT_DISPOSITION,
					attachment_header(title, &mime_type),
				));
			}
			response.content_type(mime_type).streaming(body_stream)
		}
	}
}

fn assemble_download_metadata(
	track: &Track,
	resolved_album: &Album,
	playback_info: &PlaybackInfo,
	cover_art: Option<Bytes>,
	lyrics: Option<&crate::tidal::models::Lyrics>,
	contributors: Option<&[crate::tidal::models::TrackContributor]>,
) -> TrackMetadata {
	let mut metadata =
		TrackMetadata::from_track_and_album(track, resolved_album, playback_info, cover_art)
			.with_vendor("tss");
	if let Some(lyrics) = lyrics {
		metadata = metadata.with_lyrics(lyrics);
	}
	if let Some(contributors) = contributors {
		metadata = metadata.with_contributors(contributors);
	}
	metadata
}

async fn build_download_metadata(
	api: &TidalApi,
	client: &reqwest::Client,
	track: &Track,
	playback_info: &PlaybackInfo,
	prefetched_album: Option<&Album>,
	prefetched_cover: Option<Bytes>,
) -> TrackMetadata {
	let album_fut = async {
		if prefetched_album.is_some() || track.album.id <= 0 {
			None
		} else {
			api.get_album_arc(track.album.id).await.ok()
		}
	};
	let cover_fut = async {
		if prefetched_cover.is_some() {
			return prefetched_cover;
		}
		match track.album.cover.as_deref() {
			Some(cover_ref) => fetch_cover_art(client, cover_ref, CoverArtSize::Large).await,
			None => None,
		}
	};

	let (fetched_album, cover_art, lyrics, contributors) = tokio::join!(
		album_fut,
		cover_fut,
		api.get_lyrics_arc(track.id),
		api.get_track_contributors_arc(track.id),
	);

	let resolved_album = prefetched_album
		.or(fetched_album.as_deref())
		.unwrap_or(&track.album);
	let lyrics = lyrics.ok();
	let contributors = contributors.ok();
	assemble_download_metadata(
		track,
		resolved_album,
		playback_info,
		cover_art,
		lyrics.as_deref(),
		contributors.as_deref(),
	)
}

async fn build_single_track_download_response(
	req: &HttpRequest,
	api: &TidalApi,
	client: reqwest::Client,
	playback_info: PlaybackInfo,
	fallback_id: i64,
	track: Option<&Track>,
	prefetched_album: Option<&Album>,
) -> HttpResponse {
	let Ok(manifest) = parse_playback_manifest(&playback_info) else {
		return HttpResponse::NotFound().finish();
	};
	let range_header = req
		.headers()
		.get(header::RANGE)
		.and_then(|v| v.to_str().ok());
	let tag_download = range_header.is_none();
	let metadata = match track {
		Some(track) if tag_download => Some(
			build_download_metadata(api, &client, track, &playback_info, prefetched_album, None)
				.await,
		),
		_ => None,
	};
	let fallback_title;
	let download_title = match metadata
		.as_ref()
		.and_then(|m| m.title.as_deref())
		.or_else(|| track.map(|t| t.title.as_str()).filter(|t| !t.is_empty()))
	{
		Some(title) => title,
		None => {
			fallback_title = format!("track_{fallback_id}");
			fallback_title.as_str()
		}
	};
	build_media_response(
		client,
		manifest,
		MediaResponseOptions {
			probe: PlaybackProbe::new(api.user_id(), fallback_id, Quality::HiRes, &playback_info),
			range_header,
			download_title: Some(download_title),
			metadata: metadata.as_ref(),
			metrics: None,
		},
		ChunkFetchConfig::DEFAULT,
	)
	.await
}

pub async fn download(
	req: HttpRequest,
	query: QsQuery<DownloadQuery>,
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

	let visibility_restricted = !subsonic_ctx.visibility.is_empty();
	let client = default_media_client();

	let (prefetched_album, album_tracks) = match api.get_track_arc(id).await {
		Ok(track) => {
			if visibility_restricted && !subsonic_ctx.visibility.allows_track(&track) {
				return HttpResponse::NotFound().finish();
			}
			let playback_info = match api.get_stream_url(id, Quality::HiRes).await {
				Ok(playback_info) => playback_info,
				Err(error) => {
					tracing::error!(%error, id, "failed to fetch track download URL");
					return HttpResponse::NotFound().finish();
				}
			};
			return build_single_track_download_response(
				&req,
				api,
				client,
				playback_info,
				id,
				Some(&track),
				None,
			)
			.await;
		}
		Err(track_err) => {
			let prefetched_album = if visibility_restricted {
				match api.get_album_arc(id).await {
					Ok(album) if subsonic_ctx.visibility.allows_album(&album) => Some(album),
					_ => return HttpResponse::NotFound().finish(),
				}
			} else {
				None
			};

			let album_tracks = match api.album_tracks_arc(id).await {
				Ok(tracks) => tracks,
				Err(error) => match error.as_ref() {
					TidalError::ResourceNotFound(..) | TidalError::ApiError(404, _) => {
						Arc::default()
					}
					TidalError::RateLimitAfter(seconds) => {
						return media_error_to_response(ChunkError::RateLimitAfter(*seconds));
					}
					TidalError::RateLimit | TidalError::ApiError(429, _) => {
						return HttpResponse::TooManyRequests().finish();
					}
					_ => return HttpResponse::BadGateway().finish(),
				},
			};
			if !album_tracks.is_empty() {
				(prefetched_album, album_tracks)
			} else if !visibility_restricted
				&& !matches!(track_err, TidalError::ResourceNotFound(_, _))
			{
				let playback_info = match api.get_stream_url(id, Quality::HiRes).await {
					Ok(playback_info) => playback_info,
					Err(_) => {
						tracing::error!(id, "failed to fetch download target");
						return HttpResponse::NotFound().finish();
					}
				};
				return build_single_track_download_response(
					&req,
					api,
					client,
					playback_info,
					id,
					None,
					None,
				)
				.await;
			} else {
				tracing::error!(id, "failed to fetch album download tracks");
				return HttpResponse::NotFound().finish();
			}
		}
	};

	let visibility = subsonic_ctx.visibility.clone();
	let mut iter = album_tracks
		.iter()
		.enumerate()
		.filter(|(_, track)| visibility.allows_track(track));
	let mut first_ready = None;
	for (index, track) in iter.by_ref() {
		if let Ok(info) = api.get_stream_url(track.id, Quality::HiRes).await {
			first_ready = Some((index, info));
			break;
		}
	}
	let Some((start, first_playback_info)) = first_ready else {
		return HttpResponse::NotFound().finish();
	};
	if iter.next().is_none() {
		let first_track = &album_tracks[start];
		return build_single_track_download_response(
			&req,
			api,
			client,
			first_playback_info,
			first_track.id,
			Some(first_track),
			prefetched_album.as_deref(),
		)
		.await;
	}

	let zip_name = prefetched_album
		.as_ref()
		.map(|a| a.title.as_str())
		.filter(|title| !title.is_empty())
		.or_else(|| {
			album_tracks[start..]
				.iter()
				.filter(|track| visibility.allows_track(track))
				.map(|track| track.album.title.as_str())
				.find(|title| !title.is_empty())
		})
		.map(sanitize_filename)
		.filter(|name| !name.is_empty())
		.unwrap_or_else(|| format!("album_{id}"));

	let (zip_writer, zip_reader) = tokio::io::duplex(ZIP_DUPLEX_CAPACITY);
	let http_stream = ReaderStream::with_capacity(zip_reader, ZIP_READER_CHUNK_SIZE);
	let api = api.clone();

	tokio::spawn(async move {
		let mut zip = ZipFileWriter::with_tokio(zip_writer);

		let mut albums: HashMap<i64, Arc<Album>> = HashMap::new();
		if let Some(album) = prefetched_album {
			albums.insert(album.id, album);
		}

		let mut unique_album_ids: HashSet<i64> = HashSet::new();
		let mut unique_covers: Vec<String> = Vec::new();
		let tracks = album_tracks[start..]
			.iter()
			.filter(|track| visibility.allows_track(track));
		for track in tracks.clone() {
			if track.album.id > 0 && !albums.contains_key(&track.album.id) {
				unique_album_ids.insert(track.album.id);
			}
			if let Some(cover_ref) = track.album.cover.as_deref()
				&& !cover_ref.is_empty()
				&& !unique_covers.iter().any(|existing| existing == cover_ref)
			{
				unique_covers.push(cover_ref.to_string());
			}
		}

		if !unique_album_ids.is_empty() {
			let fetched_albums: Vec<(i64, Arc<Album>)> = stream::iter(unique_album_ids)
				.map(|album_id| {
					let api = api.clone();
					async move {
						api.get_album_arc(album_id)
							.await
							.ok()
							.map(|a| (album_id, a))
					}
				})
				.buffered(4)
				.filter_map(std::future::ready)
				.collect()
				.await;
			albums.extend(fetched_albums);
		}

		let covers: HashMap<String, Bytes> = stream::iter(unique_covers)
			.map(|cover_ref| {
				let client = client.clone();
				async move {
					fetch_cover_art(&client, &cover_ref, CoverArtSize::Large)
						.await
						.map(|bytes| (cover_ref, bytes))
				}
			})
			.buffered(4)
			.filter_map(std::future::ready)
			.collect()
			.await;

		let multi_disc = tracks.clone().any(|track| {
			track_disc_number(track).is_some_and(|d| d > 1)
				|| track.album.number_of_volumes.is_some_and(|v| v > 1)
				|| albums
					.get(&track.album.id)
					.and_then(|a| a.number_of_volumes)
					.is_some_and(|v| v > 1)
		});
		let mut used_filenames = HashSet::with_capacity(album_tracks.len() - start);
		let mut initial_info = Some(first_playback_info);
		for (index, track) in tracks.enumerate() {
			let cover_art = track
				.album
				.cover
				.as_deref()
				.and_then(|cover_ref| covers.get(cover_ref).cloned());
			let resolved_album = albums
				.get(&track.album.id)
				.map(Arc::as_ref)
				.unwrap_or(&track.album);
			let (playback_info, lyrics, contributors) = match initial_info.take() {
				Some(info) => {
					let (lyrics, contributors) = tokio::join!(
						api.get_lyrics_arc(track.id),
						api.get_track_contributors_arc(track.id),
					);
					(info, lyrics.ok(), contributors.ok())
				}
				None => {
					let (info_res, lyrics, contributors) = tokio::join!(
						api.get_stream_url(track.id, Quality::HiRes),
						api.get_lyrics_arc(track.id),
						api.get_track_contributors_arc(track.id),
					);
					let Ok(info) = info_res else {
						continue;
					};
					(info, lyrics.ok(), contributors.ok())
				}
			};
			let Ok(manifest) = parse_playback_manifest(&playback_info) else {
				continue;
			};

			let metadata = assemble_download_metadata(
				track,
				resolved_album,
				&playback_info,
				cover_art,
				lyrics.as_deref(),
				contributors.as_deref(),
			);
			let safe_title =
				sanitize_filename_or(metadata.title.as_deref().unwrap_or(&track.title), "track");
			let Ok(opened) = open_manifest_stream(
				client.clone(),
				manifest,
				Some(&metadata),
				ChunkFetchConfig::DEFAULT,
			)
			.await
			else {
				continue;
			};
			let mut probe =
				PlaybackProbe::new(api.user_id(), track.id, Quality::HiRes, &playback_info)
					.map(|p| p.with_stream(&opened.content_type, None));
			drop(metadata);
			drop(playback_info);

			let content_type = opened.content_type;
			let mut track_stream = opened.stream;

			let filename = format_zip_track_filename(
				Some(track),
				index,
				&safe_title,
				content_type_extension(&content_type),
				multi_disc,
				&mut used_filenames,
			);
			let entry = ZipEntryBuilder::new(filename.clone().into(), Compression::Stored);

			if let Ok(mut writer) = zip.write_entry_stream(entry).await {
				while let Some(chunk) = track_stream.next().await {
					match chunk {
						Ok(bytes) => {
							if let Some(probe) = probe.take() {
								probe.record(&bytes);
							}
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
			header::CONTENT_DISPOSITION,
			attachment_header_with_ext(&zip_name, "zip"),
		))
		.streaming(http_stream)
}

fn stream_duration(seconds: Option<i64>, manifest: &ParsedManifest) -> Option<header::HeaderValue> {
	if let Some(seconds) = seconds.filter(|s| *s > 0) {
		return Some(header::HeaderValue::from(seconds as u64));
	}
	if let ParsedManifest::Dash {
		remux_flac: Some(timing),
		..
	} = manifest
		&& timing.ticks > 0
		&& timing.timescale > 0
	{
		let seconds = timing.ticks as f64 / timing.timescale as f64;
		return header::HeaderValue::try_from(seconds.to_string()).ok();
	}
	None
}

fn apply_stream_headers(response: &mut HttpResponse, duration: Option<header::HeaderValue>) {
	if !response.status().is_success() {
		return;
	}
	let headers = response.headers_mut();
	headers.insert(
		header::X_CONTENT_TYPE_OPTIONS,
		header::HeaderValue::from_static("nosniff"),
	);
	if let Some(duration) = duration {
		headers.insert(
			header::HeaderName::from_static("x-content-duration"),
			duration,
		);
	}
}

pub async fn stream(
	req: HttpRequest,
	query: QsQuery<StreamQuery>,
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
	let seconds = if subsonic_ctx.visibility.is_empty() {
		TRACK_CACHE.get(&id).map(|track| track.duration)
	} else {
		match api.get_track_arc(id).await {
			Ok(track) if subsonic_ctx.visibility.allows_track(&track) => Some(track.duration),
			_ => {
				metrics.record_playback_outcome("not_found");
				return HttpResponse::NotFound().finish();
			}
		}
	};

	let quality = resolve_stream_quality(query.max_bit_rate, query.format.as_deref());
	let playback_info = match api.get_stream_url(id, quality).await {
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
		.get(header::RANGE)
		.and_then(|v| v.to_str().ok());

	let duration = stream_duration(seconds, &manifest);
	let mut response = build_media_response(
		default_media_client(),
		manifest,
		MediaResponseOptions {
			probe: PlaybackProbe::new(api.user_id(), id, quality, &playback_info),
			range_header,
			download_title: None,
			metadata: None,
			metrics: Some((metrics.into_inner(), startup_started_at)),
		},
		ChunkFetchConfig::DEFAULT,
	)
	.await;
	apply_stream_headers(&mut response, duration);
	response
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetLyricsQuery {
	pub id: Option<String>,
	pub artist: Option<String>,
	pub title: Option<String>,
}

pub async fn get_lyrics(
	query: QsQuery<GetLyricsQuery>,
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
		if let Ok(Some(first)) = api.search_first_track(&search_query).await {
			track_id = Some(first.id);
		}
	}

	let q = query.0;
	let mut subsonic_lyrics = crate::api::subsonic::models::SubsonicLyrics {
		artist: q.artist,
		title: q.title,
		value: LyricsText::Plain(String::new()),
	};

	if let Some(id) = track_id {
		let allowed = if subsonic_ctx.visibility.is_empty() {
			true
		} else if !subsonic_ctx.visibility.allows_track_id(id) {
			false
		} else {
			api.get_track_arc(id)
				.await
				.is_ok_and(|track| subsonic_ctx.visibility.allows_track(&track))
		};
		if allowed && let Ok(lyrics) = api.get_lyrics_arc(id).await {
			subsonic_lyrics.value = plain_lyrics(lyrics);
		}
	}

	SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(subsonic_lyrics))
}

fn build_structured_lyrics(
	lyrics: &crate::tidal::models::Lyrics,
	track: Option<&Track>,
) -> Vec<StructuredLyrics> {
	let display_artist = track.and_then(|t| {
		let primary = t.artist.name.trim();
		if !primary.is_empty() {
			Some(primary.to_string())
		} else {
			t.artists
				.iter()
				.map(|a| a.name.trim())
				.find(|name| !name.is_empty())
				.map(str::to_string)
		}
	});
	let display_title = track
		.map(|t| t.title.trim())
		.filter(|title| !title.is_empty())
		.map(str::to_string);

	let (subtitle_entries, _, timed_sorted) = parse_lrc_entries(&lyrics.subtitles);
	if subtitle_entries.iter().any(|(start, _)| start.is_some()) {
		let mut line: Vec<LyricsLine> = subtitle_entries
			.into_iter()
			.filter_map(|(start, value)| {
				start.map(|ms| LyricsLine {
					start: Some(ms),
					value: value.to_string(),
				})
			})
			.collect();
		if !timed_sorted {
			line.sort_by_key(|entry| entry.start);
		}
		return vec![StructuredLyrics {
			display_artist,
			display_title,
			lang: "und".to_string(),
			synced: true,
			line,
		}];
	}

	let static_lines: Vec<LyricsLine> = if !lyrics.lyrics.trim().is_empty() {
		lyrics
			.lyrics
			.trim_start_matches('\u{feff}')
			.lines()
			.map(str::trim)
			.filter(|line| !line.is_empty())
			.map(|value| LyricsLine {
				start: None,
				value: value.to_string(),
			})
			.collect()
	} else {
		subtitle_entries
			.into_iter()
			.map(|(_, value)| LyricsLine {
				start: None,
				value: value.to_string(),
			})
			.collect()
	};

	if static_lines.is_empty() {
		return Vec::new();
	}

	vec![StructuredLyrics {
		display_artist,
		display_title,
		lang: "und".to_string(),
		synced: false,
		line: static_lines,
	}]
}

pub async fn get_lyrics_by_song_id(
	query: QsQuery<GetLyricsQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;

	let (track_opt, lyrics_opt) = if let Some(id) = query
		.id
		.as_deref()
		.and_then(|raw| raw.trim().parse::<i64>().ok())
	{
		if !subsonic_ctx.visibility.is_empty() {
			if !subsonic_ctx.visibility.allows_track_id(id) {
				(None, None)
			} else {
				match api.get_track_arc(id).await {
					Ok(track) if subsonic_ctx.visibility.allows_track(&track) => {
						let lyrics = api.get_lyrics_arc(id).await.ok();
						(Some(track), lyrics)
					}
					_ => (None, None),
				}
			}
		} else {
			let (track_res, lyrics_res) =
				tokio::join!(api.get_track_arc(id), api.get_lyrics_arc(id));
			(track_res.ok(), lyrics_res.ok())
		}
	} else {
		(None, None)
	};

	let structured_lyrics = lyrics_opt
		.as_deref()
		.map(|lyrics| build_structured_lyrics(lyrics, track_opt.as_deref()))
		.unwrap_or_default();

	SubsonicResponder(
		SubsonicResponseWrapper::ok().with_lyrics_list(LyricsList { structured_lyrics }),
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::media::{INITIAL_CHUNK_SIZE, STREAM_CHUNK_SIZE, resolve_byte_range};
	use actix_web::test;
	use std::time::Duration;

	#[::core::prelude::v1::test]
	fn media_throttling_preserves_retry_after() {
		let response = media_error_to_response(ChunkError::RateLimitAfter(93));
		assert_eq!(
			response.status(),
			actix_web::http::StatusCode::TOO_MANY_REQUESTS
		);
		assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "93");
	}

	#[::core::prelude::v1::test]
	fn test_parse_range_header() {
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
	}

	#[::core::prelude::v1::test]
	fn cover_lookup_only_falls_back_on_missing_resources() {
		let missing = TidalError::ResourceNotFound("track".into(), "12".into());
		assert!(matches!(cover_lookup::<()>(Err(missing)), Ok(None)));
		for error in [
			TidalError::RateLimit,
			TidalError::RateLimitAfter(30),
			TidalError::Authentication(String::new()),
			TidalError::ApiError(503, String::new()),
		] {
			assert!(cover_lookup::<()>(Err(error)).is_err());
		}
	}

	#[actix_web::test]
	async fn numeric_cover_requires_authentication_and_visible_metadata() {
		use super::super::middleware::{SubsonicContext, SubsonicContextInner};
		use super::super::visibility::VisibilityPolicy;
		use crate::tidal::api::TRACK_CACHE;
		use crate::tidal::session::{Session, SessionOptions};

		let id = 9_777_123_456i64;
		let req = test::TestRequest::get().to_http_request();
		let query = || {
			QsQuery(GetCoverArtQuery {
				id: id.to_string(),
				size: None,
			})
		};
		let response = get_cover_art(query(), req.clone()).await.respond_to(&req);
		assert_eq!(response.status(), actix_web::http::StatusCode::NOT_FOUND);

		TRACK_CACHE.insert(
			id,
			Arc::new(Track {
				id,
				album: Album {
					cover: Some("12345678-1234-1234-1234-1234567890ab".to_owned()),
					..Default::default()
				},
				..Default::default()
			}),
		);
		let session = Arc::new(Session::new(SessionOptions::default(), None));
		let context = |visibility| {
			SubsonicContext::new(SubsonicContextInner {
				db: None,
				user: "alice".to_owned(),
				format: "xml",
				tidal_api: TidalApi::new(Arc::clone(&session), false),
				use_playlists: true,
				use_favorites: true,
				use_event_batch: false,
				visibility,
			})
		};
		let uuid = "12345678-1234-1234-1234-1234567890ab";
		let expected = resolve_tidal_cover_art_url(uuid, CoverArtSize::Medium).expect("cover URL");
		req.extensions_mut()
			.insert(context(VisibilityPolicy::default()));
		for request in [
			query(),
			QsQuery(GetCoverArtQuery {
				id: uuid.into(),
				size: None,
			}),
		] {
			let response = get_cover_art(request, req.clone()).await.respond_to(&req);
			assert_eq!(response.status(), actix_web::http::StatusCode::FOUND);
			assert_eq!(
				response.headers().get(header::LOCATION).expect("location"),
				expected.as_str()
			);
			assert!(
				actix_web::body::to_bytes(response.into_body())
					.await
					.is_ok_and(|body| body.is_empty())
			);
		}
		req.extensions_mut()
			.insert(context(VisibilityPolicy::new([], [], [id])));
		let response = get_cover_art(query(), req.clone()).await.respond_to(&req);
		TRACK_CACHE.invalidate(&id);
		assert_eq!(response.status(), actix_web::http::StatusCode::NOT_FOUND);
	}

	#[actix_web::test]
	async fn test_get_cover_art_uuid_transformation() {
		let req = test::TestRequest::get().to_http_request();
		let query = QsQuery(GetCoverArtQuery {
			id: "12345678-1234-1234-1234-1234567890ab".to_string(),
			size: None,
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
	async fn test_get_cover_art_respects_size_param() {
		let uuid = "12345678-1234-1234-1234-1234567890ab";
		for (size, expected_dim) in [
			(Some(64), "160x160.jpg"),
			(Some(160), "160x160.jpg"),
			(Some(161), "320x320.jpg"),
			(Some(320), "320x320.jpg"),
			(Some(321), "750x750.jpg"),
			(Some(600), "750x750.jpg"),
			(Some(750), "750x750.jpg"),
			(Some(751), "1280x1280.jpg"),
			(Some(1280), "1280x1280.jpg"),
			(Some(0), "750x750.jpg"),
			(None, "750x750.jpg"),
		] {
			let req = test::TestRequest::get().to_http_request();
			let query = QsQuery(GetCoverArtQuery {
				id: uuid.to_string(),
				size,
			});

			let resp = get_cover_art(query, req).await.respond_to(
				&test::TestRequest::get()
					.uri("/rest/getCoverArt")
					.to_http_request(),
			);

			assert_eq!(resp.status(), actix_web::http::StatusCode::FOUND);
			assert_eq!(
				resp.headers().get("Location").unwrap(),
				&format!(
					"https://resources.tidal.com/images/12345678/1234/1234/1234/1234567890ab/{expected_dim}"
				)
			);
		}
	}

	#[actix_web::test]
	async fn test_get_cover_art_collage_transformation() {
		let req = test::TestRequest::get().to_http_request();
		let query = QsQuery(GetCoverArtQuery {
			id: "COLLAGE:aaaa-bbbb-cccc,dddd-eeee-ffff".to_string(),
			size: None,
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
			let query = QsQuery(GetCoverArtQuery {
				id: url.to_string(),
				size: None,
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
			let query = QsQuery(GetCoverArtQuery {
				id: bad_id.to_string(),
				size: None,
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

	#[::core::prelude::v1::test]
	fn test_resolve_stream_quality_mapping() {
		assert_eq!(resolve_stream_quality(Some(1), None), Quality::Low);
		assert_eq!(resolve_stream_quality(Some(64), None), Quality::Low);
		assert_eq!(resolve_stream_quality(Some(96), None), Quality::Low);

		assert_eq!(resolve_stream_quality(Some(97), None), Quality::High);
		assert_eq!(resolve_stream_quality(Some(192), None), Quality::High);
		assert_eq!(resolve_stream_quality(Some(320), None), Quality::High);

		assert_eq!(resolve_stream_quality(Some(321), None), Quality::Lossless);
		assert_eq!(resolve_stream_quality(Some(1411), None), Quality::Lossless);

		assert_eq!(resolve_stream_quality(None, None), Quality::HiRes);
		assert_eq!(resolve_stream_quality(Some(0), None), Quality::HiRes);
		assert_eq!(resolve_stream_quality(Some(1412), None), Quality::HiRes);
		assert_eq!(resolve_stream_quality(Some(9216), None), Quality::HiRes);

		assert_eq!(
			resolve_stream_quality(Some(64), Some("raw")),
			Quality::HiRes
		);
		assert_eq!(
			resolve_stream_quality(Some(128), Some("RAW")),
			Quality::HiRes
		);
		assert_eq!(
			resolve_stream_quality(Some(128), Some("mp3")),
			Quality::High
		);
	}

	#[::core::prelude::v1::test]
	fn stream_headers_report_available_duration_on_whole_and_partial_streams() {
		let bts = ParsedManifest::Bts {
			urls: Vec::new(),
			mime_type: None,
		};
		let mut partial = HttpResponse::PartialContent().finish();
		apply_stream_headers(&mut partial, stream_duration(Some(135), &bts));
		assert_eq!(
			partial
				.headers()
				.get("x-content-duration")
				.and_then(|v| v.to_str().ok()),
			Some("135")
		);
		assert_eq!(
			partial
				.headers()
				.get(header::X_CONTENT_TYPE_OPTIONS)
				.and_then(|v| v.to_str().ok()),
			Some("nosniff")
		);

		let dash = |timescale| ParsedManifest::Dash {
			urls: Vec::new(),
			mime_type: "audio/flac".into(),
			remux_flac: Some(crate::tidal::media::FlacRemux {
				ticks: 120_000,
				timescale,
			}),
		};
		let mut whole = HttpResponse::Ok().finish();
		apply_stream_headers(&mut whole, stream_duration(None, &dash(48_000)));
		assert_eq!(
			whole
				.headers()
				.get("x-content-duration")
				.and_then(|v| v.to_str().ok()),
			Some("2.5")
		);
		assert!(stream_duration(Some(0), &dash(0)).is_none());
		assert!(stream_duration(Some(-1), &bts).is_none());
		let mut unknown = HttpResponse::Ok().finish();
		apply_stream_headers(&mut unknown, stream_duration(None, &bts));
		assert!(
			unknown
				.headers()
				.contains_key(header::X_CONTENT_TYPE_OPTIONS)
		);
		assert!(!unknown.headers().contains_key("x-content-duration"));
		let mut error = HttpResponse::TooManyRequests().finish();
		apply_stream_headers(&mut error, stream_duration(Some(135), &bts));
		assert!(!error.headers().contains_key("x-content-duration"));
	}

	#[::core::prelude::v1::test]
	fn test_stream_query_deserialization() {
		let q: StreamQuery =
			serde_qs::from_str("id=12345&maxBitRate=320&format=raw&u=alice&v=1.16.1").unwrap();
		assert_eq!(q.id, "12345");
		assert_eq!(q.max_bit_rate, Some(320));
		assert_eq!(q.format.as_deref(), Some("raw"));
	}

	#[::core::prelude::v1::test]
	fn test_zip_track_filename_disc_prefix_and_deduplication() {
		let mut used = HashSet::new();
		let single_track = Track {
			track_number: 4,
			volume_number: 1,
			..Default::default()
		};
		assert_eq!(
			format_zip_track_filename(
				Some(&single_track),
				0,
				"Track Four",
				"flac",
				false,
				&mut used
			),
			"04 - Track Four.flac"
		);
		assert_eq!(
			format_zip_track_filename(None, 2, "Untitled", "flac", false, &mut used),
			"03 - Untitled.flac"
		);
		assert_eq!(
			format_zip_track_filename(
				Some(&single_track),
				1,
				"Track Four",
				"flac",
				false,
				&mut used
			),
			"04 - Track Four (2).flac"
		);
		assert_eq!(
			format_zip_track_filename(
				Some(&single_track),
				2,
				"track four",
				"flac",
				false,
				&mut used
			),
			"04 - track four (3).flac"
		);

		let mut multi_used = HashSet::new();
		let disc1 = Track {
			track_number: 1,
			volume_number: 1,
			disc_number: Some(1),
			..Default::default()
		};
		let disc2 = Track {
			track_number: 1,
			volume_number: 2,
			disc_number: None,
			..Default::default()
		};
		assert_eq!(
			format_zip_track_filename(Some(&disc1), 0, "Intro", "flac", true, &mut multi_used),
			"D01-01 - Intro.flac"
		);
		assert_eq!(
			format_zip_track_filename(Some(&disc2), 1, "Intro", "flac", true, &mut multi_used),
			"D02-01 - Intro.flac"
		);
		assert_eq!(
			format_zip_track_filename(Some(&disc2), 2, "Intro", "flac", true, &mut multi_used),
			"D02-01 - Intro (2).flac"
		);
	}

	#[::core::prelude::v1::test]
	fn legacy_lyrics_prefer_shared_plain_text_and_strip_subtitle_timing() {
		let cached = Arc::new(Lyrics {
			lyrics: "\u{feff}alpha\n\nbeta".into(),
			subtitles: "[00:02]other".into(),
			..Default::default()
		});
		let text = plain_lyrics(Arc::clone(&cached));
		assert!(matches!(&text, LyricsText::Cached(shared) if Arc::ptr_eq(shared, &cached)));
		assert_eq!(text.as_str(), "alpha\n\nbeta");
		assert_eq!(
			serde_json::to_value(&text).expect("serializable text"),
			"alpha\n\nbeta"
		);
		let fallback = plain_lyrics(Arc::new(Lyrics {
			lyrics: "\u{feff} \n".into(),
			subtitles: "[ar:artist]\n[00:02][00:04] beta\n[00:03]gamma".into(),
			..Default::default()
		}));
		assert_eq!(fallback.as_str(), "beta\ngamma\nbeta");
		let mixed = plain_lyrics(Arc::new(Lyrics {
			subtitles: "[00:02]beta\n[Bridge]\n[00:03]gamma".into(),
			..Default::default()
		}));
		assert_eq!(mixed.as_str(), "beta\n[Bridge]\ngamma");
		assert!(plain_lyrics(Arc::default()).as_str().is_empty());
	}

	#[::core::prelude::v1::test]
	fn test_parse_lrc_lines_synced_and_plain_fallback() {
		let synced = "\u{feff}[ti:Sample Song]\n\
			[ar:Sample Artist]\n\
			[00:12.34] First line\n\
			[01:02.005]Second line\n\
			\n\
			[02:00.5] Third line\n\
			[02:10] Fourth line\n\
			[02:20.00]\n";
		assert_eq!(
			parse_lrc_lines(synced),
			vec![
				(Some(12_340), "First line".to_string()),
				(Some(62_005), "Second line".to_string()),
				(Some(120_500), "Third line".to_string()),
				(Some(130_000), "Fourth line".to_string()),
				(Some(140_000), "".to_string()),
			]
		);

		let repeated = "[00:10.00][01:20.50] Chorus\n[00:25.25] Verse\n";
		assert_eq!(
			parse_lrc_lines(repeated),
			vec![
				(Some(10_000), "Chorus".to_string()),
				(Some(25_250), "Verse".to_string()),
				(Some(80_500), "Chorus".to_string()),
			]
		);

		let plain = "[Chorus]\nHello world\n\nSecond verse\r\n";
		assert_eq!(
			parse_lrc_lines(plain),
			vec![
				(None, "[Chorus]".to_string()),
				(None, "Hello world".to_string()),
				(None, "Second verse".to_string()),
			]
		);

		assert!(parse_lrc_lines("   \n\t\n").is_empty());

		assert_eq!(
			parse_lrc_lines("[99:99.00] Not a valid time\n[ab:cd.ef] Also plain"),
			vec![
				(None, "[99:99.00] Not a valid time".to_string()),
				(None, "[ab:cd.ef] Also plain".to_string()),
			]
		);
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
		let metrics = Arc::new(Metrics::new(false).unwrap());
		let client = default_media_client();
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
				probe: None,
				range_header: None,
				download_title: None,
				metadata: None,
				metrics: Some((Arc::clone(&metrics), std::time::Instant::now())),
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
				probe: None,
				range_header: Some("bytes=100-599"),
				download_title: Some("my:track"),
				metadata: None,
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
				probe: None,
				range_header: Some("bytes=-256"),
				download_title: None,
				metadata: None,
				metrics: Some((Arc::clone(&metrics), std::time::Instant::now())),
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
				probe: None,
				range_header: Some(&format!("bytes={total_len}-")),
				download_title: None,
				metadata: None,
				metrics: Some((Arc::clone(&metrics), std::time::Instant::now())),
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
				probe: None,
				range_header: Some("bytes=0-10, 20-30"),
				download_title: None,
				metadata: None,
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
				probe: None,
				range_header: None,
				download_title: Some("dash/track"),
				metadata: None,
				metrics: Some((Arc::clone(&metrics), std::time::Instant::now())),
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
	}

	#[actix_web::test]
	async fn test_get_lyrics_by_song_id_synced_xml_and_json() {
		use actix_web::body::to_bytes;

		let lyrics = crate::tidal::models::Lyrics {
			track_id: 1001,
			lyrics: "First line\nSecond line".to_string(),
			subtitles: "[ti:Get Lucky]\n[00:12.34] First line\n[01:05.50] Second line\n"
				.to_string(),
			..Default::default()
		};
		let mut track = Track {
			id: 1001,
			title: "Get Lucky".to_string(),
			..Default::default()
		};
		track.artist.name = "Daft Punk".to_string();

		let structured_lyrics = build_structured_lyrics(&lyrics, Some(&track));
		let wrapper =
			SubsonicResponseWrapper::ok().with_lyrics_list(LyricsList { structured_lyrics });

		let xml_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?id=1001&f=xml")
			.to_http_request();
		let xml_resp = SubsonicResponder(wrapper).respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);
		let xml_body_bytes = to_bytes(xml_resp.into_body())
			.await
			.expect("read XML response body");
		let xml_body = String::from_utf8_lossy(&xml_body_bytes).into_owned();
		assert!(xml_body.contains(
			"<lyricsList><structuredLyrics displayArtist=\"Daft Punk\" displayTitle=\"Get Lucky\" lang=\"und\" synced=\"true\"><line start=\"12340\">First line</line><line start=\"65500\">Second line</line></structuredLyrics></lyricsList>"
		));

		let json_wrapper = SubsonicResponseWrapper::ok().with_lyrics_list(LyricsList {
			structured_lyrics: build_structured_lyrics(&lyrics, Some(&track)),
		});
		let json_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?id=1001&f=json")
			.to_http_request();
		let json_resp = SubsonicResponder(json_wrapper).respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);
		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap();
		let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
		assert_eq!(
			parsed["subsonic-response"]["lyricsList"],
			serde_json::json!({
				"structuredLyrics": [
					{
						"displayArtist": "Daft Punk",
						"displayTitle": "Get Lucky",
						"lang": "und",
						"synced": true,
						"line": [
							{ "start": 12340, "value": "First line" },
							{ "start": 65500, "value": "Second line" }
						]
					}
				]
			})
		);
	}

	#[actix_web::test]
	async fn test_get_lyrics_by_song_id_static_unsynced_xml_and_json() {
		use crate::tidal::models::entities::Artist;
		use actix_web::body::to_bytes;

		let lyrics = crate::tidal::models::Lyrics {
			track_id: 2002,
			lyrics: "\u{feff}Line one\n\nLine two\r\n".to_string(),
			subtitles: String::new(),
			..Default::default()
		};
		let track = Track {
			id: 2002,
			title: "Static Song".to_string(),
			artists: vec![Artist {
				name: "Fallback Artist".to_string(),
				..Default::default()
			}],
			..Default::default()
		};

		let xml_wrapper = SubsonicResponseWrapper::ok().with_lyrics_list(LyricsList {
			structured_lyrics: build_structured_lyrics(&lyrics, Some(&track)),
		});
		let xml_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?id=2002&f=xml")
			.to_http_request();
		let xml_resp = SubsonicResponder(xml_wrapper).respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);
		let xml_body_bytes = to_bytes(xml_resp.into_body())
			.await
			.expect("read XML response body");
		let xml_body = String::from_utf8_lossy(&xml_body_bytes).into_owned();
		assert!(xml_body.contains(
			"<lyricsList><structuredLyrics displayArtist=\"Fallback Artist\" displayTitle=\"Static Song\" lang=\"und\" synced=\"false\"><line>Line one</line><line>Line two</line></structuredLyrics></lyricsList>"
		));
		assert!(!xml_body.contains("start="));

		let json_wrapper = SubsonicResponseWrapper::ok().with_lyrics_list(LyricsList {
			structured_lyrics: build_structured_lyrics(&lyrics, Some(&track)),
		});
		let json_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?id=2002&f=json")
			.to_http_request();
		let json_resp = SubsonicResponder(json_wrapper).respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);
		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap();
		let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
		assert_eq!(
			parsed["subsonic-response"]["lyricsList"],
			serde_json::json!({
				"structuredLyrics": [
					{
						"displayArtist": "Fallback Artist",
						"displayTitle": "Static Song",
						"lang": "und",
						"synced": false,
						"line": [
							{ "value": "Line one" },
							{ "value": "Line two" }
						]
					}
				]
			})
		);
	}

	#[actix_web::test]
	async fn test_get_lyrics_by_song_id_empty_and_blocked_returns_empty_list() {
		use crate::api::subsonic::middleware::{SubsonicContext, SubsonicContextInner};
		use crate::api::subsonic::visibility::VisibilityPolicy;
		use crate::tidal::session::{Session, SessionOptions};
		use crate::util::http_client::MergedQueryString;
		use actix_web::body::to_bytes;
		use actix_web::{FromRequest, dev::Payload};
		use std::sync::Arc;

		let empty = crate::tidal::models::Lyrics::default();
		assert!(build_structured_lyrics(&empty, None).is_empty());

		let session = Arc::new(Session::new(SessionOptions::default(), None));

		let post_req = test::TestRequest::post()
			.uri("/rest/getLyricsBySongId")
			.to_http_request();
		post_req
			.extensions_mut()
			.insert(SubsonicContext::new(SubsonicContextInner {
				db: None,
				user: "alice".to_string(),
				format: "json",
				tidal_api: TidalApi::new(Arc::clone(&session), false),
				use_playlists: true,
				use_favorites: true,
				use_event_batch: false,
				visibility: VisibilityPolicy::new([], [], [42]),
			}));
		post_req
			.extensions_mut()
			.insert(MergedQueryString("id=42&f=json".to_string()));

		let mut payload = Payload::None;
		let query = QsQuery::<GetLyricsQuery>::from_request(&post_req, &mut payload)
			.await
			.expect("POST formPost query extraction");
		let ctx = web::ReqData::<SubsonicContext>::from_request(&post_req, &mut payload)
			.await
			.expect("context extraction");

		let post_resp = get_lyrics_by_song_id(query, ctx)
			.await
			.respond_to(&post_req);
		assert_eq!(post_resp.status(), actix_web::http::StatusCode::OK);
		let post_body = to_bytes(post_resp.into_body())
			.await
			.ok()
			.expect("read POST response body");
		let post_json: serde_json::Value = serde_json::from_slice(&post_body).unwrap();
		assert_eq!(post_json["subsonic-response"]["status"], "ok");
		assert_eq!(
			post_json["subsonic-response"]["lyricsList"],
			serde_json::json!({ "structuredLyrics": [] })
		);

		let xml_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?id=not-a-number&f=xml")
			.to_http_request();
		xml_req
			.extensions_mut()
			.insert(SubsonicContext::new(SubsonicContextInner {
				db: None,
				user: "alice".to_string(),
				format: "xml",
				tidal_api: TidalApi::new(session, false),
				use_playlists: true,
				use_favorites: true,
				use_event_batch: false,
				visibility: VisibilityPolicy::default(),
			}));
		let query_xml = QsQuery::<GetLyricsQuery>::from_request(&xml_req, &mut payload)
			.await
			.expect("XML query extraction");
		let ctx_xml = web::ReqData::<SubsonicContext>::from_request(&xml_req, &mut payload)
			.await
			.expect("context extraction");

		let xml_resp = get_lyrics_by_song_id(query_xml, ctx_xml)
			.await
			.respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);
		let xml_body_bytes = to_bytes(xml_resp.into_body())
			.await
			.ok()
			.expect("read XML response body");
		let xml_body = String::from_utf8_lossy(&xml_body_bytes).into_owned();
		assert!(xml_body.contains("<lyricsList/>"));
	}

	#[::core::prelude::v1::test]
	fn test_build_structured_lyrics_mixed_lrc_filters_untimed_and_sorts() {
		let lyrics = crate::tidal::models::Lyrics {
			track_id: 3003,
			lyrics: String::new(),
			subtitles: "[Chorus]\n[01:00.00] Later line\nUntimed note\n[00:10.50] Earlier line\n"
				.to_string(),
			..Default::default()
		};
		let structured = build_structured_lyrics(&lyrics, None);
		assert_eq!(structured.len(), 1);
		assert!(structured[0].synced);
		assert_eq!(structured[0].line.len(), 2);
		assert_eq!(structured[0].line[0].start, Some(10_500));
		assert_eq!(structured[0].line[0].value, "Earlier line");
		assert_eq!(structured[0].line[1].start, Some(60_000));
		assert_eq!(structured[0].line[1].value, "Later line");
	}

	#[actix_web::test]
	async fn test_http_media_stream_tracks_metrics_and_releases_active_gauge() {
		use actix_web::body::to_bytes;
		use std::net::{IpAddr, Ipv4Addr, SocketAddr};

		let metrics = Arc::new(Metrics::new(true).unwrap());
		let source: MediaByteStream = Box::pin(stream::iter([
			Ok(Bytes::from_static(b"hello ")),
			Ok(Bytes::from_static(b"world")),
		]));
		let tracked = into_http_body_stream(source, Some((Arc::clone(&metrics), "bts")));
		let resp = HttpResponse::Ok().streaming(tracked);
		let body = to_bytes(resp.into_body()).await.unwrap();
		assert_eq!(body.as_ref(), b"hello world");

		let metrics_req = test::TestRequest::get()
			.uri("/metrics")
			.peer_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234))
			.to_http_request();
		let metrics_resp =
			crate::metrics::endpoint(metrics_req, web::Data::from(Arc::clone(&metrics))).await;
		assert_eq!(metrics_resp.status(), actix_web::http::StatusCode::OK);
		let metrics_body = to_bytes(metrics_resp.into_body()).await.unwrap();
		let metrics_text = String::from_utf8_lossy(&metrics_body);
		assert!(metrics_text.contains("tss_playback_active_streams 0"));
		assert!(metrics_text.contains("tss_playback_bytes_total{delivery=\"bts\"} 11"));
	}
}
