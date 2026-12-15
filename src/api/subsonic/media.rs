use crate::api::subsonic::models::SubsonicResponseWrapper;
use crate::api::subsonic::response::SubsonicResponder;
use crate::metrics::Metrics;
use crate::tidal::api::TidalApi;
use crate::tidal::media::{
	ByteRangeRequest, Bytes, ChunkError, ChunkFetchConfig, CoverArtSize, ManifestError,
	MediaByteStream, ParsedManifest, TrackMetadata, content_type_extension, default_media_client,
	fetch_cover_art, open_dash_stream, open_manifest_stream, parse_playback_manifest,
	resolve_bts_stream, resolve_tidal_cover_art_url, sanitize_filename, sanitize_filename_or,
};
use crate::tidal::models::{Album, PlaybackInfo, Quality, Track};
use actix_web::{HttpMessage, HttpRequest, HttpResponse, Responder, web};
use async_zip::tokio::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use futures_util::AsyncWriteExt;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use serde::Deserialize;
use tokio_util::io::ReaderStream;

#[derive(Deserialize)]
pub struct GetCoverArtQuery {
	pub id: String,
}

pub async fn get_cover_art(
	query: web::Query<GetCoverArtQuery>,
	req: actix_web::HttpRequest,
) -> impl Responder {
	let id = query.id.trim();

	if let Some(image_url) = resolve_tidal_cover_art_url(id, CoverArtSize::Medium) {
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

			if let Some(image_url) = cover_ref
				.as_deref()
				.and_then(|reference| resolve_tidal_cover_art_url(reference, CoverArtSize::Medium))
			{
				return HttpResponse::Found()
					.append_header(("Location", image_url))
					.finish();
			}
		}
	}

	HttpResponse::NotFound().finish()
}

#[derive(Deserialize)]
pub struct StreamQuery {
	pub id: String,
}

#[derive(Deserialize)]
pub struct DownloadQuery {
	pub id: String,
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

fn chunk_error_to_actix(err: ChunkError) -> actix_web::Error {
	match err {
		ChunkError::Timeout => actix_web::error::ErrorGatewayTimeout("upstream media timeout"),
		_ => actix_web::error::ErrorBadGateway("upstream media error"),
	}
}

fn bts_error_to_response(err: ChunkError) -> HttpResponse {
	match err {
		ChunkError::RangeNotSatisfiable(total) => {
			let mut resp = HttpResponse::RangeNotSatisfiable();
			if let Some(total) = total {
				resp.append_header(("Content-Range", format!("bytes */{total}")));
			}
			resp.finish()
		}
		_ => HttpResponse::BadGateway().finish(),
	}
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
	metadata: Option<&'a TrackMetadata>,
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
					let err_resp = bts_error_to_response(err);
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
				match open_dash_stream(urls, client, config, remux_flac, options.metadata).await {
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

async fn build_download_metadata(
	api: &TidalApi,
	client: &reqwest::Client,
	track: &Track,
	playback_info: &PlaybackInfo,
	prefetched_album: Option<&Album>,
	prefetched_cover: Option<Bytes>,
) -> TrackMetadata {
	let album_fut = async {
		match prefetched_album {
			Some(album) => Some(album.clone()),
			None if track.album.id > 0 => api.get_album(track.album.id).await.ok(),
			None => None,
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
		api.get_lyrics(track.id),
		api.get_track_contributors(track.id),
	);

	let resolved_album = fetched_album.as_ref().unwrap_or(&track.album);
	let mut metadata =
		TrackMetadata::from_track_and_album(track, resolved_album, playback_info, cover_art)
			.with_vendor("tss");
	if let Ok(lyrics) = lyrics {
		metadata = metadata.with_lyrics(&lyrics);
	}
	if let Ok(contributors) = contributors {
		metadata = metadata.with_contributors(&contributors);
	}
	metadata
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
		match api.get_stream_url(id, Quality::HiRes).await {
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
						match api.get_stream_url(track.id, Quality::HiRes).await {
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
			Some(track) => match api.get_stream_url(id, Quality::HiRes).await {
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
					match api.get_stream_url(track.id, Quality::HiRes).await {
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

	let client = default_media_client();

	if playback_infos.len() == 1 {
		let item = &playback_infos[0];
		if let Ok(manifest) = parse_playback_manifest(&item.playback_info) {
			let range_header = req
				.headers()
				.get(actix_web::http::header::RANGE)
				.and_then(|v| v.to_str().ok());
			let tag_download = range_header.is_none();
			let metadata = match &item.track {
				Some(track) if tag_download => Some(
					build_download_metadata(api, &client, track, &item.playback_info, None, None)
						.await,
				),
				_ => None,
			};
			let download_title = metadata
				.as_ref()
				.and_then(|m| m.title.as_deref())
				.unwrap_or(item.title.as_str());
			return build_media_response(
				client,
				manifest,
				MediaResponseOptions {
					range_header,
					download_title: Some(download_title),
					metadata: metadata.as_ref(),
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
	let api = api.clone();

	tokio::spawn(async move {
		let mut zip = ZipFileWriter::with_tokio(zip_writer);

		let unique_album_ids: Vec<i64> = playback_infos
			.iter()
			.filter_map(|item| item.track.as_ref().map(|t| t.album.id))
			.filter(|album_id| *album_id > 0)
			.collect::<std::collections::HashSet<_>>()
			.into_iter()
			.collect();

		let albums: std::collections::HashMap<i64, Album> = stream::iter(unique_album_ids)
			.map(|album_id| {
				let api = api.clone();
				async move { api.get_album(album_id).await.ok().map(|a| (album_id, a)) }
			})
			.buffered(4)
			.filter_map(std::future::ready)
			.collect()
			.await;

		let unique_covers: Vec<String> = playback_infos
			.iter()
			.filter_map(|item| item.track.as_ref()?.album.cover.clone())
			.collect::<std::collections::HashSet<_>>()
			.into_iter()
			.collect();

		let covers: std::collections::HashMap<String, Bytes> = stream::iter(unique_covers)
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

		for (index, item) in playback_infos.into_iter().enumerate() {
			let Ok(manifest) = parse_playback_manifest(&item.playback_info) else {
				continue;
			};

			let metadata = match &item.track {
				Some(track) => {
					let cover_art = track
						.album
						.cover
						.as_deref()
						.and_then(|cover_ref| covers.get(cover_ref).cloned());
					Some(
						build_download_metadata(
							&api,
							&client,
							track,
							&item.playback_info,
							albums.get(&track.album.id),
							cover_art,
						)
						.await,
					)
				}
				None => None,
			};
			let safe_title = sanitize_filename_or(
				metadata
					.as_ref()
					.and_then(|m| m.title.as_deref())
					.unwrap_or(&item.title),
				"track",
			);
			let Ok(opened) = open_manifest_stream(
				client.clone(),
				manifest,
				metadata.as_ref(),
				ChunkFetchConfig::DEFAULT,
			)
			.await
			else {
				continue;
			};
			let content_type = opened.content_type;
			let mut track_stream = opened.stream;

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

	let playback_info = match api.get_stream_url(id, Quality::HiRes).await {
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
		default_media_client(),
		manifest,
		MediaResponseOptions {
			range_header,
			download_title: None,
			metadata: None,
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
	use crate::tidal::media::{INITIAL_CHUNK_SIZE, STREAM_CHUNK_SIZE, resolve_byte_range};
	use actix_web::test;
	use std::time::Duration;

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
				range_header: None,
				download_title: None,
				metadata: None,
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
				range_header: Some("bytes=-256"),
				download_title: None,
				metadata: None,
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
				metadata: None,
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
				range_header: None,
				download_title: Some("dash/track"),
				metadata: None,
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
}
