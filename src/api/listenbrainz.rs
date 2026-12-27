use crate::api::ui::render_user_update;
use crate::tidal::manager::TidalClientManager;
use crate::util::http_client;
use crate::util::session::{StatusMessage, extract_user_id, set_flash};
use actix_session::Session;
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use rand::RngExt;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use thiserror::Error;

const DEFAULT_API_URL: &str = "https://api.listenbrainz.org";
const MAX_LISTENS_PER_REQUEST: usize = 1000;
const STATS_RANGES: &[&str] = &["all_time", "this_year", "this_month", "month"];

#[derive(Debug, Error)]
pub enum ListenBrainzError {
	#[error("Network or HTTP request error: {0}")]
	Http(#[from] reqwest::Error),

	#[error("Failed to parse ListenBrainz response: {0}")]
	Parse(#[from] serde_json::Error),

	#[error("ListenBrainz API error ({0}): {1}")]
	Api(u16, String),

	#[error("Invalid ListenBrainz user token")]
	InvalidToken,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ListenBrainzAlbum {
	pub artist: String,
	pub album: String,
	pub track: Option<String>,
}

pub struct ScrobbleTrack {
	pub track: String,
	pub artist: String,
	pub album: Option<String>,
	pub duration: Option<i64>,
	pub timestamp: i64,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum AlbumKind {
	Recent,
	Frequent,
	Newest,
}

type AlbumPage = Arc<[ListenBrainzAlbum]>;
type AlbumKey = ([u8; 32], u64, AlbumKind, u32);

fn album_page_weight(_: &AlbumKey, page: &AlbumPage) -> u32 {
	let mut bytes = size_of::<AlbumKey>() + size_of::<AlbumPage>() + size_of_val(page.as_ref());
	for row in page.iter() {
		bytes += row.album.capacity() + row.artist.capacity();
		bytes += row.track.as_ref().map_or(0, String::capacity);
	}
	bytes.min(u32::MAX as usize) as u32
}

pub struct ListenBrainzClient {
	base_url: String,
	validate_token_url: String,
	submit_listens_url: String,
	prefer_ipv4: AtomicBool,
	links: moka::sync::Cache<[u8; 32], u64>,
	next_link: AtomicU64,
	albums: moka::future::Cache<AlbumKey, AlbumPage>,
}

pub static LISTENBRAINZ_CLIENT: LazyLock<ListenBrainzClient> =
	LazyLock::new(ListenBrainzClient::from_env);

static IPV4_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
	let builder = reqwest::Client::builder()
		.timeout(Duration::from_secs(30))
		.pool_max_idle_per_host(2)
		.pool_idle_timeout(Duration::from_secs(60))
		.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

	#[cfg(debug_assertions)]
	let builder = builder.danger_accept_invalid_certs(true);

	builder.build().unwrap_or_default()
});

fn cow_trimmed_into_string(value: Cow<'_, str>) -> String {
	let trimmed = value.trim();
	match value {
		Cow::Owned(s) if trimmed.len() == s.len() => s,
		_ => trimmed.to_owned(),
	}
}

fn auth_header_value(token: Option<&str>) -> Option<String> {
	let trimmed = token.map(str::trim).filter(|t| !t.is_empty())?;
	let mut header = String::with_capacity(6 + trimmed.len());
	header.push_str("Token ");
	header.push_str(trimmed);
	Some(header)
}

impl ListenBrainzClient {
	fn build_client(base_url: String) -> Self {
		let validate_token_url = format!("{base_url}/1/validate-token");
		let submit_listens_url = format!("{base_url}/1/submit-listens");
		Self {
			base_url,
			validate_token_url,
			submit_listens_url,
			prefer_ipv4: AtomicBool::new(false),
			links: moka::sync::Cache::builder()
				.max_capacity(1024)
				.time_to_idle(Duration::from_secs(60))
				.build(),
			next_link: AtomicU64::new(1),
			albums: moka::future::Cache::builder()
				.max_capacity(1024 * 1024)
				.time_to_live(Duration::from_secs(10))
				.weigher(album_page_weight)
				.build(),
		}
	}

	fn from_env() -> Self {
		let base_url = std::env::var("LISTENBRAINZ_API_URL")
			.ok()
			.map(|s| s.trim().trim_end_matches('/').to_string())
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| DEFAULT_API_URL.to_string());
		Self::build_client(base_url)
	}

	#[cfg(test)]
	pub fn with_base_url(base_url: impl Into<String>) -> Self {
		let base_url = base_url.into().trim().trim_end_matches('/').to_string();
		Self::build_client(if base_url.is_empty() {
			DEFAULT_API_URL.to_string()
		} else {
			base_url
		})
	}

	async fn send_with_fallback<F>(&self, build: F) -> Result<reqwest::Response, reqwest::Error>
	where
		F: Fn(&reqwest::Client) -> reqwest::RequestBuilder,
	{
		let use_ipv4_first = self.prefer_ipv4.load(Ordering::Relaxed);
		let primary_res = if use_ipv4_first {
			build(&IPV4_HTTP_CLIENT).send().await
		} else {
			let default_client = http_client();
			build(&default_client).send().await
		};

		match primary_res {
			Ok(resp) => Ok(resp),
			Err(err) if err.is_connect() || err.is_request() => {
				let fallback_res = if use_ipv4_first {
					let default_client = http_client();
					build(&default_client).send().await
				} else {
					build(&IPV4_HTTP_CLIENT).send().await
				};
				match fallback_res {
					Ok(resp) => {
						let next_prefer_ipv4 = !use_ipv4_first;
						self.prefer_ipv4.store(next_prefer_ipv4, Ordering::Relaxed);
						tracing::info!(
							prefer_ipv4 = next_prefer_ipv4,
							"ListenBrainz request succeeded via fallback transport"
						);
						Ok(resp)
					}
					Err(retry_err) => {
						tracing::warn!(
							primary_error = ?err,
							fallback_error = ?retry_err,
							"ListenBrainz fallback transport also failed"
						);
						Err(retry_err)
					}
				}
			}
			Err(err) => Err(err),
		}
	}

	fn api_error_from_response(status: reqwest::StatusCode, body_text: &str) -> ListenBrainzError {
		let message = serde_json::from_str::<ApiErrorBody<'_>>(body_text)
			.ok()
			.and_then(|parsed| parsed.error.or(parsed.message))
			.filter(|m| !m.trim().is_empty())
			.map(Cow::into_owned)
			.unwrap_or_else(|| {
				let trimmed = body_text.trim();
				if trimmed.is_empty() {
					status
						.canonical_reason()
						.unwrap_or("HTTP error")
						.to_string()
				} else if let Some((idx, _)) = trimmed.char_indices().nth(200) {
					let mut msg = String::with_capacity(idx + 3);
					msg.push_str(&trimmed[..idx]);
					msg.push_str("...");
					msg
				} else {
					trimmed.to_string()
				}
			});
		ListenBrainzError::Api(status.as_u16(), message)
	}

	fn invalidate_albums(&self, token: &str) {
		let fingerprint: [u8; 32] = Sha256::digest(token.trim().as_bytes()).into();
		self.links.invalidate(&fingerprint);
	}

	pub async fn album_list(
		&self,
		username: &str,
		token: Option<&str>,
		kind: &str,
		limit: u32,
	) -> Result<AlbumPage, Arc<ListenBrainzError>> {
		let kind = match kind {
			"recent" => AlbumKind::Recent,
			"frequent" => AlbumKind::Frequent,
			"newest" => AlbumKind::Newest,
			"random" => {
				return self
					.random_albums(username, token, limit)
					.await
					.map(Arc::from)
					.map_err(Arc::new);
			}
			_ => {
				return Err(Arc::new(ListenBrainzError::Api(
					400,
					"Invalid album list type".into(),
				)));
			}
		};
		let link = token
			.map(str::trim)
			.filter(|token| !token.is_empty())
			.map_or(0, |token| {
				let fingerprint = Sha256::digest(token.as_bytes()).into();
				self.links.get_with(fingerprint, || {
					self.next_link.fetch_add(1, Ordering::Relaxed)
				})
			});
		let key = (
			Sha256::digest(username.as_bytes()).into(),
			link,
			kind,
			limit,
		);
		self.albums
			.try_get_with(key, async {
				match kind {
					AlbumKind::Recent => self.recent_tracks(username, token, limit).await,
					AlbumKind::Frequent => self.top_albums(username, token, limit, None).await,
					AlbumKind::Newest => self.fresh_releases(username, token, limit).await,
				}
				.map(Arc::from)
			})
			.await
	}

	pub async fn validate_token(&self, token: &str) -> Result<String, ListenBrainzError> {
		let Some(auth_header) = auth_header_value(Some(token)) else {
			return Err(ListenBrainzError::InvalidToken);
		};

		let res = self
			.send_with_fallback(|client| {
				client
					.get(&self.validate_token_url)
					.header("Authorization", &auth_header)
			})
			.await?;
		let status = res.status();
		if matches!(status.as_u16(), 400 | 401) {
			return Err(ListenBrainzError::InvalidToken);
		}
		let body = res.bytes().await?;
		if !status.is_success() {
			let body_text = String::from_utf8_lossy(&body);
			return Err(Self::api_error_from_response(status, &body_text));
		}

		let parsed: ValidateTokenResponse<'_> = serde_json::from_slice(&body)?;
		if parsed.valid
			&& let Some(user_name) = parsed.user_name
		{
			let trimmed = user_name.trim();
			if !trimmed.is_empty() {
				self.invalidate_albums(token);
				return Ok(cow_trimmed_into_string(user_name));
			}
		}

		Err(ListenBrainzError::InvalidToken)
	}

	async fn fetch_top_releases(
		&self,
		username: &str,
		token: Option<&str>,
		range: &str,
		limit: u32,
		offset: Option<u32>,
	) -> Result<Option<(Vec<ListenBrainzAlbum>, u32)>, ListenBrainzError> {
		let url = format!(
			"{}/1/stats/user/{}/releases",
			self.base_url,
			urlencoding::encode(username)
		);
		let query = TopReleasesQuery {
			range,
			count: limit,
			offset,
		};
		let auth_header = auth_header_value(token);

		let res = self
			.send_with_fallback(|client| {
				let mut req = client.get(&url).query(&query);
				if let Some(auth) = &auth_header {
					req = req.header("Authorization", auth);
				}
				req
			})
			.await?;
		let status = res.status();
		if status == reqwest::StatusCode::NO_CONTENT {
			tracing::debug!(
				username = %username,
				range = %range,
				offset = ?offset,
				limit,
				url = %url,
				"ListenBrainz stats returned 204 No Content"
			);
			return Ok(None);
		}
		let body = res.bytes().await?;
		if !status.is_success() {
			let body_text = String::from_utf8_lossy(&body);
			return Err(Self::api_error_from_response(status, &body_text));
		}

		let parsed: StatsReleasesResponse<'_> = serde_json::from_slice(&body)?;
		let mut albums = Vec::with_capacity(parsed.payload.releases.len());
		for entry in parsed.payload.releases {
			if entry.artist_name.trim().is_empty() || entry.release_name.trim().is_empty() {
				continue;
			}
			albums.push(ListenBrainzAlbum {
				track: None,
				artist: cow_trimmed_into_string(entry.artist_name),
				album: cow_trimmed_into_string(entry.release_name),
			});
		}

		tracing::debug!(
			username = %username,
			range = %range,
			offset = ?offset,
			limit,
			total_release_count = parsed.payload.total_release_count,
			returned = albums.len(),
			albums = ?albums,
			"Fetched ListenBrainz top releases"
		);

		Ok(Some((albums, parsed.payload.total_release_count)))
	}

	async fn fetch_top_releases_with_fallback(
		&self,
		username: &str,
		token: Option<&str>,
		limit: u32,
		offset: Option<u32>,
	) -> Result<Option<(&'static str, Vec<ListenBrainzAlbum>, u32)>, ListenBrainzError> {
		for &range in STATS_RANGES {
			if let Some((albums, total_release_count)) = self
				.fetch_top_releases(username, token, range, limit, offset)
				.await?
			{
				tracing::debug!(
					username = %username,
					selected_range = range,
					total_release_count,
					returned = albums.len(),
					"Selected ListenBrainz stats range"
				);
				return Ok(Some((range, albums, total_release_count)));
			}
		}
		tracing::debug!(
			username = %username,
			ranges = ?STATS_RANGES,
			"All ListenBrainz stats ranges returned 204 No Content, falling back to listens"
		);
		Ok(None)
	}

	async fn fetch_user_listens_raw(
		&self,
		username: &str,
		token: Option<&str>,
		count: u32,
	) -> Result<Option<web::Bytes>, ListenBrainzError> {
		let url = format!(
			"{}/1/user/{}/listens",
			self.base_url,
			urlencoding::encode(username)
		);
		let auth_header = auth_header_value(token);

		let res = self
			.send_with_fallback(|client| {
				let mut req = client.get(&url).query(&[("count", count)]);
				if let Some(auth) = &auth_header {
					req = req.header("Authorization", auth);
				}
				req
			})
			.await?;
		let status = res.status();
		if status == reqwest::StatusCode::NO_CONTENT {
			tracing::debug!(
				username = %username,
				count,
				url = %url,
				"ListenBrainz user listens returned 204 No Content"
			);
			return Ok(None);
		}
		let body = res.bytes().await?;
		if !status.is_success() {
			let body_text = String::from_utf8_lossy(&body);
			return Err(Self::api_error_from_response(status, &body_text));
		}

		Ok(Some(body))
	}

	pub async fn top_albums(
		&self,
		username: &str,
		token: Option<&str>,
		limit: u32,
		offset: Option<u32>,
	) -> Result<Vec<ListenBrainzAlbum>, ListenBrainzError> {
		if let Some((_, albums, _)) = self
			.fetch_top_releases_with_fallback(username, token, limit, offset)
			.await?
		{
			return Ok(albums);
		}

		let Some(body) = self.fetch_user_listens_raw(username, token, 1000).await? else {
			return Ok(Vec::new());
		};
		let parsed: UserListensResponse<'_> = serde_json::from_slice(&body)?;

		let mut counts: HashMap<(&str, &str), (usize, usize)> =
			HashMap::with_capacity(parsed.payload.listens.len().min(256));
		for (idx, listen) in parsed.payload.listens.iter().enumerate() {
			let artist = listen.track_metadata.artist_name.trim();
			let Some(album) = listen.track_metadata.release_name.as_deref().map(str::trim) else {
				continue;
			};
			if artist.is_empty() || album.is_empty() {
				continue;
			}
			counts
				.entry((artist, album))
				.and_modify(|(count, _)| *count += 1)
				.or_insert((1, idx));
		}

		let mut ranked: Vec<_> = counts.into_iter().collect();
		ranked.sort_unstable_by(|(_, (count_a, first_a)), (_, (count_b, first_b))| {
			count_b.cmp(count_a).then_with(|| first_a.cmp(first_b))
		});

		let skip = offset.unwrap_or(0) as usize;
		let take = limit as usize;
		let result: Vec<_> = ranked
			.into_iter()
			.skip(skip)
			.take(take)
			.map(|((artist, album), _)| ListenBrainzAlbum {
				track: None,
				artist: artist.to_owned(),
				album: album.to_owned(),
			})
			.collect();

		tracing::debug!(
			username = %username,
			limit,
			offset = ?offset,
			returned = result.len(),
			albums = ?result,
			"Aggregated ListenBrainz top albums from recent listens"
		);

		Ok(result)
	}

	pub async fn random_albums(
		&self,
		username: &str,
		token: Option<&str>,
		limit: u32,
	) -> Result<Vec<ListenBrainzAlbum>, ListenBrainzError> {
		let page = rand::rng().random_range(0..10u32);
		let offset = page.saturating_mul(limit);

		let albums = if let Some((range, mut albums, total_release_count)) = self
			.fetch_top_releases_with_fallback(username, token, limit, Some(offset))
			.await?
		{
			if albums.is_empty() && offset > 0 {
				let retry_offset = if total_release_count > 0 {
					let max_offset = total_release_count.saturating_sub(limit);
					if max_offset > 0 {
						rand::rng().random_range(0..=max_offset)
					} else {
						0
					}
				} else {
					0
				};

				if let Some((retry_albums, _)) = self
					.fetch_top_releases(username, token, range, limit, Some(retry_offset))
					.await?
				{
					albums = retry_albums;
				}
			}
			albums.shuffle(&mut rand::rng());
			albums.truncate(limit as usize);
			albums
		} else if let Some(body) = self.fetch_user_listens_raw(username, token, 1000).await? {
			let parsed: UserListensResponse<'_> = serde_json::from_slice(&body)?;
			let mut seen = HashSet::with_capacity(parsed.payload.listens.len().min(256));
			let mut unique = Vec::with_capacity(parsed.payload.listens.len().min(256));
			for listen in &parsed.payload.listens {
				let artist = listen.track_metadata.artist_name.trim();
				let Some(album) = listen.track_metadata.release_name.as_deref().map(str::trim)
				else {
					continue;
				};
				if artist.is_empty() || album.is_empty() {
					continue;
				}
				if seen.insert((artist, album)) {
					unique.push((artist, album));
				}
			}
			let chosen_len = unique.len().min(limit as usize);
			let (chosen, _) = unique.partial_shuffle(&mut rand::rng(), chosen_len);
			chosen
				.iter()
				.map(|&(artist, album)| ListenBrainzAlbum {
					track: None,
					artist: artist.to_owned(),
					album: album.to_owned(),
				})
				.collect()
		} else {
			Vec::new()
		};

		tracing::debug!(
			username = %username,
			limit,
			offset,
			returned = albums.len(),
			albums = ?albums,
			"Fetched ListenBrainz random albums"
		);
		Ok(albums)
	}

	pub async fn recent_tracks(
		&self,
		username: &str,
		token: Option<&str>,
		limit: u32,
	) -> Result<Vec<ListenBrainzAlbum>, ListenBrainzError> {
		let limit_usize = limit as usize;
		if limit_usize == 0 {
			return Ok(Vec::new());
		}

		let fetch_count = limit.saturating_mul(4).clamp(50, 1000);
		let Some(body) = self
			.fetch_user_listens_raw(username, token, fetch_count)
			.await?
		else {
			return Ok(Vec::new());
		};
		let parsed: UserListensResponse<'_> = serde_json::from_slice(&body)?;

		let mut seen = HashSet::with_capacity(limit_usize);
		let mut albums = Vec::with_capacity(limit_usize);
		for listen in &parsed.payload.listens {
			if albums.len() >= limit_usize {
				break;
			}
			let metadata = &listen.track_metadata;
			let artist = metadata.artist_name.trim();
			let album = metadata.release_name.as_deref().unwrap_or_default().trim();
			let track = metadata
				.track_name
				.as_ref()
				.map(|name| name.0.trim())
				.filter(|s| !s.is_empty());
			if artist.is_empty() || (album.is_empty() && track.is_none()) {
				continue;
			}
			let song_key = if album.is_empty() { track } else { None };
			if seen.insert((artist, album, song_key)) {
				albums.push(ListenBrainzAlbum {
					track: track.map(str::to_owned),
					artist: artist.to_owned(),
					album: album.to_owned(),
				});
			}
		}

		tracing::debug!(
			username = %username,
			limit,
			returned = albums.len(),
			albums = ?albums,
			"Fetched ListenBrainz recent albums"
		);
		Ok(albums)
	}

	pub async fn fresh_releases(
		&self,
		username: &str,
		token: Option<&str>,
		limit: u32,
	) -> Result<Vec<ListenBrainzAlbum>, ListenBrainzError> {
		let limit_usize = limit as usize;
		if limit_usize == 0 {
			return Ok(Vec::new());
		}

		let url = format!(
			"{}/1/user/{}/fresh_releases",
			self.base_url,
			urlencoding::encode(username)
		);
		let query = [
			("sort", "release_date"),
			("past", "true"),
			("future", "false"),
			("days", "90"),
		];
		let auth_header = auth_header_value(token);

		let res = self
			.send_with_fallback(|client| {
				let mut req = client.get(&url).query(&query);
				if let Some(auth) = &auth_header {
					req = req.header("Authorization", auth);
				}
				req
			})
			.await?;
		let status = res.status();
		if status == reqwest::StatusCode::NO_CONTENT {
			tracing::debug!(
				username = %username,
				url = %url,
				"ListenBrainz fresh releases returned 204 No Content"
			);
			return Ok(Vec::new());
		}
		let body = res.bytes().await?;
		if !status.is_success() {
			let body_text = String::from_utf8_lossy(&body);
			return Err(Self::api_error_from_response(status, &body_text));
		}

		let parsed: FreshReleasesResponse<'_> = serde_json::from_slice(&body)?;
		let mut entries: Vec<(&str, i64, &str, &str)> =
			Vec::with_capacity(parsed.payload.releases.len());
		for entry in &parsed.payload.releases {
			let artist = entry.artist_credit_name.trim();
			let album = entry.release_name.trim();
			if artist.is_empty() || album.is_empty() {
				continue;
			}
			entries.push((
				entry.release_date.as_ref(),
				entry.confidence.unwrap_or(0),
				artist,
				album,
			));
		}

		entries.sort_unstable_by(|(date_a, conf_a, _, _), (date_b, conf_b, _, _)| {
			date_b.cmp(date_a).then_with(|| conf_b.cmp(conf_a))
		});

		let mut seen = HashSet::with_capacity(limit_usize.min(entries.len()));
		let mut albums = Vec::with_capacity(limit_usize.min(entries.len()));
		for (_, _, artist, album) in entries {
			if albums.len() >= limit_usize {
				break;
			}
			if seen.insert((artist, album)) {
				albums.push(ListenBrainzAlbum {
					track: None,
					artist: artist.to_owned(),
					album: album.to_owned(),
				});
			}
		}

		tracing::debug!(
			username = %username,
			limit,
			returned = albums.len(),
			albums = ?albums,
			"Fetched ListenBrainz fresh releases"
		);
		Ok(albums)
	}

	pub async fn now_playing(
		&self,
		token: &str,
		track: &str,
		artist: &str,
		album: Option<&str>,
		duration: Option<i64>,
	) -> Result<(), ListenBrainzError> {
		let track = track.trim();
		let artist = artist.trim();
		if track.is_empty() || artist.is_empty() {
			tracing::debug!("Skipping ListenBrainz now_playing due to empty track or artist");
			return Ok(());
		}

		let items = [build_listen_payload(None, track, artist, album, duration)];
		let payload = SubmitListensRequest {
			listen_type: "playing_now",
			payload: &items,
		};
		self.submit_listens(token, &payload).await
	}

	pub async fn scrobble(
		&self,
		token: &str,
		tracks: &[ScrobbleTrack],
	) -> Result<(), ListenBrainzError> {
		if let [single] = tracks {
			let track = single.track.trim();
			let artist = single.artist.trim();
			if track.is_empty() || artist.is_empty() {
				tracing::debug!(
					"Skipping ListenBrainz scrobble entry due to empty track or artist"
				);
				return Ok(());
			}
			let items = [build_listen_payload(
				Some(single.timestamp),
				track,
				artist,
				single.album.as_deref(),
				single.duration,
			)];
			let payload = SubmitListensRequest {
				listen_type: "single",
				payload: &items,
			};
			return self.submit_listens(token, &payload).await;
		}

		let mut batch = Vec::with_capacity(tracks.len().min(MAX_LISTENS_PER_REQUEST));
		for t in tracks {
			let track = t.track.trim();
			let artist = t.artist.trim();
			if track.is_empty() || artist.is_empty() {
				tracing::debug!(
					"Skipping ListenBrainz scrobble entry due to empty track or artist"
				);
				continue;
			}
			batch.push(build_listen_payload(
				Some(t.timestamp),
				track,
				artist,
				t.album.as_deref(),
				t.duration,
			));
			if batch.len() == MAX_LISTENS_PER_REQUEST {
				let payload = SubmitListensRequest {
					listen_type: "import",
					payload: &batch,
				};
				self.submit_listens(token, &payload).await?;
				batch.clear();
			}
		}

		if !batch.is_empty() {
			let listen_type = if batch.len() == 1 { "single" } else { "import" };
			let payload = SubmitListensRequest {
				listen_type,
				payload: &batch,
			};
			self.submit_listens(token, &payload).await?;
		}
		Ok(())
	}

	async fn submit_listens(
		&self,
		token: &str,
		payload: &SubmitListensRequest<'_>,
	) -> Result<(), ListenBrainzError> {
		let Some(auth_header) = auth_header_value(Some(token)) else {
			return Err(ListenBrainzError::InvalidToken);
		};

		let res = self
			.send_with_fallback(|client| {
				client
					.post(&self.submit_listens_url)
					.header("Authorization", &auth_header)
					.json(payload)
			})
			.await?;
		let status = res.status();
		if status == reqwest::StatusCode::UNAUTHORIZED {
			return Err(ListenBrainzError::InvalidToken);
		}
		if !status.is_success() {
			let body_text = res.text().await.unwrap_or_default();
			return Err(Self::api_error_from_response(status, &body_text));
		}
		if payload.listen_type != "playing_now" {
			self.invalidate_albums(token);
		}
		Ok(())
	}
}

fn build_listen_payload<'a>(
	listened_at: Option<i64>,
	track: &'a str,
	artist: &'a str,
	album: Option<&'a str>,
	duration: Option<i64>,
) -> SubmitListenItem<'a> {
	let release_name = album.map(str::trim).filter(|a| !a.is_empty());
	let duration_ms = duration.filter(|&d| d > 0).map(|d| d.saturating_mul(1000));

	SubmitListenItem {
		listened_at,
		track_metadata: SubmitTrackMetadata {
			artist_name: artist,
			track_name: track,
			release_name,
			additional_info: SubmitAdditionalInfo {
				submission_client: "tss",
				duration_ms,
			},
		},
	}
}

#[derive(Serialize)]
struct TopReleasesQuery<'a> {
	range: &'a str,
	count: u32,
	#[serde(skip_serializing_if = "Option::is_none")]
	offset: Option<u32>,
}

#[derive(Deserialize)]
struct ApiErrorBody<'a> {
	#[serde(default, borrow)]
	error: Option<Cow<'a, str>>,
	#[serde(default, borrow)]
	message: Option<Cow<'a, str>>,
}

#[derive(Debug, Deserialize)]
struct ValidateTokenResponse<'a> {
	#[serde(default)]
	valid: bool,
	#[serde(default, borrow)]
	user_name: Option<Cow<'a, str>>,
}

#[derive(Debug, Deserialize)]
struct StatsReleasesResponse<'a> {
	#[serde(borrow)]
	payload: StatsReleasesPayload<'a>,
}

#[derive(Debug, Deserialize)]
struct StatsReleasesPayload<'a> {
	#[serde(default, borrow)]
	releases: Vec<StatsReleaseEntry<'a>>,
	#[serde(default)]
	total_release_count: u32,
}

#[derive(Debug, Deserialize)]
struct StatsReleaseEntry<'a> {
	#[serde(default, borrow)]
	artist_name: Cow<'a, str>,
	#[serde(default, borrow)]
	release_name: Cow<'a, str>,
}

#[derive(Debug, Deserialize)]
struct FreshReleasesResponse<'a> {
	#[serde(borrow)]
	payload: FreshReleasesPayload<'a>,
}

#[derive(Debug, Deserialize)]
struct FreshReleasesPayload<'a> {
	#[serde(default, borrow)]
	releases: Vec<FreshReleaseEntry<'a>>,
}

#[derive(Debug, Deserialize)]
struct FreshReleaseEntry<'a> {
	#[serde(default, borrow)]
	artist_credit_name: Cow<'a, str>,
	#[serde(default, borrow)]
	release_name: Cow<'a, str>,
	#[serde(default, borrow)]
	release_date: Cow<'a, str>,
	#[serde(default)]
	confidence: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct UserListensResponse<'a> {
	#[serde(borrow)]
	payload: UserListensPayload<'a>,
}

#[derive(Debug, Deserialize)]
struct UserListensPayload<'a> {
	#[serde(default, borrow)]
	listens: Vec<UserListenEntry<'a>>,
}

#[derive(Debug, Deserialize)]
struct UserListenEntry<'a> {
	#[serde(borrow)]
	track_metadata: ListenTrackMetadata<'a>,
}

#[derive(Debug, Deserialize)]
struct TrackName<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Debug, Deserialize)]
struct ListenTrackMetadata<'a> {
	#[serde(default, borrow)]
	track_name: Option<TrackName<'a>>,
	#[serde(default, borrow)]
	artist_name: Cow<'a, str>,
	#[serde(default, borrow)]
	release_name: Option<Cow<'a, str>>,
}

#[derive(Debug, Serialize)]
struct SubmitListensRequest<'a> {
	listen_type: &'a str,
	payload: &'a [SubmitListenItem<'a>],
}

#[derive(Debug, Serialize)]
struct SubmitListenItem<'a> {
	#[serde(skip_serializing_if = "Option::is_none")]
	listened_at: Option<i64>,
	track_metadata: SubmitTrackMetadata<'a>,
}

#[derive(Debug, Serialize)]
struct SubmitTrackMetadata<'a> {
	artist_name: &'a str,
	track_name: &'a str,
	#[serde(skip_serializing_if = "Option::is_none")]
	release_name: Option<&'a str>,
	additional_info: SubmitAdditionalInfo<'a>,
}

#[derive(Debug, Serialize)]
struct SubmitAdditionalInfo<'a> {
	submission_client: &'a str,
	#[serde(skip_serializing_if = "Option::is_none")]
	duration_ms: Option<i64>,
}

#[derive(Deserialize)]
struct UnlinkReq {
	username: String,
}

pub fn config(cfg: &mut web::ServiceConfig) {
	cfg.route("/api/listenbrainz/unlink", web::post().to(unlink_api))
		.route("/listenbrainz/unlink", web::post().to(unlink_form));
}

async fn unlink_api(
	body: web::Json<UnlinkReq>,
	req: HttpRequest,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		return HttpResponse::Unauthorized()
			.content_type("application/json")
			.body(r#"{"error":"Unauthorized"}"#);
	};

	let body = body.into_inner();
	match manager
		.db
		.unlink_listenbrainz_account_for_owner(&body.username, &tidal_user_id)
		.await
	{
		Ok(true) => HttpResponse::Ok()
			.content_type("application/json")
			.body(r#"{"success":true}"#),
		Ok(false) => HttpResponse::Forbidden()
			.content_type("application/json")
			.body(r#"{"error":"User not found or does not belong to this Tidal account"}"#),
		Err(error) => {
			tracing::error!(error = %error, "Failed to unlink ListenBrainz account");
			HttpResponse::InternalServerError()
				.content_type("application/json")
				.body(r#"{"error":"Failed to unlink ListenBrainz account"}"#)
		}
	}
}

async fn unlink_form(
	form: web::Form<UnlinkReq>,
	req: HttpRequest,
	session: Session,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let Some(tidal_user_id) = extract_user_id(&req, &manager).await else {
		if req.headers().contains_key("HX-Request") {
			return HttpResponse::Unauthorized().finish();
		}
		set_flash(&session, "error", "Not authenticated");
		return HttpResponse::SeeOther()
			.append_header(("Location", "/"))
			.finish();
	};

	let form = form.into_inner();
	let status = match manager
		.db
		.unlink_listenbrainz_account_for_owner(&form.username, &tidal_user_id)
		.await
	{
		Ok(true) => StatusMessage::Success(format!(
			"ListenBrainz account unlinked for \"{}\"",
			form.username
		)),
		Ok(false) => {
			StatusMessage::Error("User not found or does not belong to this Tidal account".into())
		}
		Err(error) => {
			tracing::error!(error = %error, "Failed to unlink ListenBrainz account");
			StatusMessage::Error("Failed to unlink ListenBrainz account".into())
		}
	};

	render_user_update(&req, &session, &manager, &tidal_user_id, Some(status)).await
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	use tokio::net::TcpListener;

	async fn spawn_mock_server(
		responses: Vec<(&'static str, String)>,
	) -> (String, tokio::task::JoinHandle<Vec<(String, String)>>) {
		let listener = TcpListener::bind("127.0.0.1:0")
			.await
			.expect("bind mock listener");
		let addr = listener.local_addr().expect("listener local addr");
		let base_url = format!("http://{addr}");

		let handle = tokio::spawn(async move {
			let mut recorded = Vec::with_capacity(responses.len());
			for (status_line, body) in responses {
				let (mut socket, _) = listener.accept().await.expect("accept mock connection");
				let mut buf = Vec::new();
				let mut tmp = [0u8; 4096];
				let mut header_end = None;
				let mut content_length = 0usize;

				loop {
					let n = socket.read(&mut tmp).await.expect("read request");
					if n == 0 {
						break;
					}
					buf.extend_from_slice(&tmp[..n]);

					if header_end.is_none()
						&& let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
					{
						let end = pos + 4;
						header_end = Some(end);
						let header_str = String::from_utf8_lossy(&buf[..end]);
						for line in header_str.lines() {
							if let Some((name, val)) = line.split_once(':')
								&& name.trim().eq_ignore_ascii_case("content-length")
							{
								content_length = val.trim().parse().unwrap_or(0);
							}
						}
					}

					if let Some(end) = header_end
						&& buf.len() >= end + content_length
					{
						break;
					}
				}

				let raw = String::from_utf8_lossy(&buf);
				let (headers, req_body) = if let Some(end) = header_end {
					(
						raw[..end].to_string(),
						raw[end..end + content_length].to_string(),
					)
				} else {
					(raw.to_string(), String::new())
				};
				recorded.push((headers, req_body));

				let resp = if status_line.starts_with("204") {
					format!("HTTP/1.1 {status_line}\r\nConnection: close\r\n\r\n")
				} else {
					format!(
						"HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
						body.len()
					)
				};
				socket
					.write_all(resp.as_bytes())
					.await
					.expect("write mock response");
			}
			recorded
		});

		(base_url, handle)
	}

	#[test]
	fn test_submit_listens_serialization() {
		let np_items = [build_listen_payload(
			None,
			"Track One",
			"Artist One",
			Some("  "),
			Some(0),
		)];
		let now_playing = SubmitListensRequest {
			listen_type: "playing_now",
			payload: &np_items,
		};
		let np_json = serde_json::to_value(&now_playing).expect("serialize playing_now");
		assert_eq!(np_json["listen_type"], "playing_now");
		assert!(np_json["payload"][0].get("listened_at").is_none());
		assert!(
			np_json["payload"][0]["track_metadata"]
				.get("release_name")
				.is_none()
		);
		assert!(
			np_json["payload"][0]["track_metadata"]["additional_info"]
				.get("duration_ms")
				.is_none()
		);
		assert_eq!(
			np_json["payload"][0]["track_metadata"]["additional_info"]["submission_client"],
			"tss"
		);

		let single_items = [build_listen_payload(
			Some(1_700_000_000),
			"Track Two",
			"Artist Two",
			Some("Album Two"),
			Some(213),
		)];
		let single = SubmitListensRequest {
			listen_type: "single",
			payload: &single_items,
		};
		let single_json = serde_json::to_value(&single).expect("serialize single");
		assert_eq!(single_json["listen_type"], "single");
		assert_eq!(single_json["payload"][0]["listened_at"], 1_700_000_000);
		assert_eq!(
			single_json["payload"][0]["track_metadata"]["release_name"],
			"Album Two"
		);
		assert_eq!(
			single_json["payload"][0]["track_metadata"]["additional_info"]["duration_ms"],
			213_000
		);

		let import_items = [
			build_listen_payload(Some(100), "T1", "A1", None, Some(10)),
			build_listen_payload(Some(200), "T2", "A2", Some("Al2"), None),
		];
		let import = SubmitListensRequest {
			listen_type: "import",
			payload: &import_items,
		};
		let import_json = serde_json::to_value(&import).expect("serialize import");
		assert_eq!(import_json["listen_type"], "import");
		assert_eq!(import_json["payload"].as_array().unwrap().len(), 2);
	}

	#[tokio::test]
	async fn test_validate_token_valid_and_invalid() {
		let (base_url, handle) = spawn_mock_server(vec![
			(
				"200 OK",
				r#"{"code":200,"message":"Token valid.","valid":true,"user_name":"alice"}"#
					.to_string(),
			),
			(
				"200 OK",
				r#"{"code":200,"message":"Token invalid.","valid":false}"#.to_string(),
			),
			(
				"401 Unauthorized",
				r#"{"error":"Unauthorized"}"#.to_string(),
			),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(format!("{base_url}/"));

		let user = client
			.validate_token("  secret-token  ")
			.await
			.expect("valid token");
		assert_eq!(user, "alice");

		assert!(matches!(
			client.validate_token("bad-token").await,
			Err(ListenBrainzError::InvalidToken)
		));
		assert!(matches!(
			client.validate_token("unauthorized-token").await,
			Err(ListenBrainzError::InvalidToken)
		));
		assert!(matches!(
			client.validate_token("   ").await,
			Err(ListenBrainzError::InvalidToken)
		));

		let recorded = handle.await.expect("mock server task");
		assert!(
			recorded[0]
				.0
				.to_ascii_lowercase()
				.contains("authorization: token secret-token")
		);
	}

	#[tokio::test]
	async fn test_top_albums_and_no_content() {
		let (base_url, handle) = spawn_mock_server(vec![
			(
				"200 OK",
				r#"{
					"payload": {
						"total_release_count": 2,
						"releases": [
							{"artist_name": "Boards of Canada", "release_name": "Geogaddi"},
							{"artist_name": "   ", "release_name": "Missing Artist"},
							{"artist_name": "Burial", "release_name": "Untrue"}
						]
					}
				}"#
				.to_string(),
			),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("200 OK", r#"{"payload":{"listens":[]}}"#.to_string()),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let albums = client
			.top_albums("alice", Some("tok"), 10, Some(0))
			.await
			.expect("top albums 200");
		assert_eq!(
			albums,
			vec![
				ListenBrainzAlbum {
					track: None,
					artist: "Boards of Canada".to_string(),
					album: "Geogaddi".to_string(),
				},
				ListenBrainzAlbum {
					track: None,
					artist: "Burial".to_string(),
					album: "Untrue".to_string(),
				},
			]
		);

		let empty = client
			.top_albums("new_user", None, 10, None)
			.await
			.expect("top albums 204");
		assert!(empty.is_empty());

		let recorded = handle.await.expect("mock server task");
		assert!(recorded[0].0.contains("/1/stats/user/alice/releases"));
		assert!(recorded[0].0.contains("range=all_time"));
		assert!(recorded[0].0.contains("count=10"));
		assert!(recorded[0].0.contains("offset=0"));
		assert!(recorded[5].0.contains("/1/user/new_user/listens"));
	}

	#[tokio::test]
	async fn test_top_albums_falls_back_to_this_month_range() {
		let (base_url, handle) = spawn_mock_server(vec![
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			(
				"200 OK",
				r#"{
					"payload": {
						"total_release_count": 1,
						"releases": [
							{"artist_name": "NF", "release_name": "Therapy Session"}
						]
					}
				}"#
				.to_string(),
			),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let albums = client
			.top_albums("alice", None, 10, None)
			.await
			.expect("top albums fallback to this_month");
		assert_eq!(
			albums,
			vec![ListenBrainzAlbum {
				track: None,
				artist: "NF".to_string(),
				album: "Therapy Session".to_string(),
			}]
		);

		let recorded = handle.await.expect("mock server task");
		assert!(recorded[0].0.contains("range=all_time"));
		assert!(recorded[1].0.contains("range=this_year"));
		assert!(recorded[2].0.contains("range=this_month"));
	}

	#[tokio::test]
	async fn test_top_albums_falls_back_to_listens_aggregation() {
		let (base_url, _handle) = spawn_mock_server(vec![
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			(
				"200 OK",
				r#"{
					"payload": {
						"listens": [
							{"track_metadata": {"artist_name": "Artist A", "release_name": "Album 1"}},
							{"track_metadata": {"artist_name": "Artist B", "release_name": "Album 2"}},
							{"track_metadata": {"artist_name": "Artist B", "release_name": "Album 2"}},
							{"track_metadata": {"artist_name": "Artist C", "release_name": "Album 3"}}
						]
					}
				}"#
				.to_string(),
			),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let albums = client
			.top_albums("alice", None, 2, None)
			.await
			.expect("top albums listens fallback");
		assert_eq!(
			albums,
			vec![
				ListenBrainzAlbum {
					track: None,
					artist: "Artist B".to_string(),
					album: "Album 2".to_string(),
				},
				ListenBrainzAlbum {
					track: None,
					artist: "Artist A".to_string(),
					album: "Album 1".to_string(),
				},
			]
		);
	}

	#[tokio::test]
	async fn test_random_albums_falls_back_to_listens_when_stats_unavailable() {
		let (base_url, _handle) = spawn_mock_server(vec![
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			(
				"200 OK",
				r#"{
					"payload": {
						"listens": [
							{"track_metadata": {"artist_name": "Artist A", "release_name": "Album 1"}},
							{"track_metadata": {"artist_name": "Artist A", "release_name": "Album 1"}},
							{"track_metadata": {"artist_name": "Artist B", "release_name": "Album 2"}}
						]
					}
				}"#
				.to_string(),
			),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let mut albums = client
			.random_albums("alice", None, 10)
			.await
			.expect("random albums listens fallback");
		albums.sort_by(|a, b| a.artist.cmp(&b.artist));
		assert_eq!(
			albums,
			vec![
				ListenBrainzAlbum {
					track: None,
					artist: "Artist A".to_string(),
					album: "Album 1".to_string(),
				},
				ListenBrainzAlbum {
					track: None,
					artist: "Artist B".to_string(),
					album: "Album 2".to_string(),
				},
			]
		);
	}

	#[tokio::test]
	async fn album_lists_share_only_matching_reads() {
		let recent = r#"{"payload":{"listens":[{"track_metadata":{"artist_name":"A","release_name":"B","track_name":"C"}}]}}"#;
		let raw: UserListensResponse<'_> = serde_json::from_str(recent).expect("listen");
		assert!(matches!(
			raw.payload.listens[0].track_metadata.track_name,
			Some(TrackName(Cow::Borrowed("C")))
		));
		let (url, server) = spawn_mock_server(vec![("200 OK", recent.into()); 4]).await;
		let client = ListenBrainzClient::with_base_url(url);
		let read = || client.album_list("alice", Some("first"), "recent", 20);
		let (a, b) = tokio::join!(read(), read());
		let page = a.expect("first page");
		assert_eq!(page[0].track.as_deref(), Some("C"));
		assert!(Arc::ptr_eq(&page, &b.expect("concurrent page")));
		assert!(Arc::ptr_eq(&page, &read().await.expect("cached page")));
		for (name, token, limit) in [
			("bob", "first", 20),
			("alice", "second", 20),
			("alice", "first", 30),
		] {
			let other = client
				.album_list(name, Some(token), "recent", limit)
				.await
				.expect("separate page");
			assert!(!Arc::ptr_eq(&page, &other));
		}
		assert_eq!(server.await.expect("requests").len(), 4);
	}

	#[tokio::test]
	async fn album_lists_retry_errors_and_keep_random_independent() {
		let stats = r#"{"payload":{"total_release_count":1,"releases":[{"artist_name":"A","release_name":"B"}]}}"#;
		let (url, server) = spawn_mock_server(vec![
			("503 Service Unavailable", String::new()),
			("200 OK", stats.into()),
			("204 No Content", String::new()),
			("200 OK", stats.into()),
			("200 OK", stats.into()),
		])
		.await;
		let client = ListenBrainzClient::with_base_url(url);
		let read = |kind| client.album_list("alice", None, kind, 10);
		assert!(read("frequent").await.is_err());
		let stats = read("frequent").await.expect("retry");
		assert_eq!(stats[0].track, None);
		assert!(Arc::ptr_eq(
			&stats,
			&read("frequent").await.expect("cached stats")
		));
		assert!(read("newest").await.expect("empty newest").is_empty());
		assert!(read("newest").await.expect("cached newest").is_empty());
		let random = read("random").await.expect("random");
		assert!(!Arc::ptr_eq(
			&random,
			&read("random").await.expect("another random")
		));
		assert_eq!(server.await.expect("requests").len(), 5);
	}

	#[tokio::test]
	async fn successful_scrobbles_and_relinks_refresh_album_lists() {
		let (url, server) = spawn_mock_server(vec![
			("204 No Content", String::new()),
			("200 OK", String::new()),
			("204 No Content", String::new()),
			("200 OK", r#"{"valid":true,"user_name":"alice"}"#.into()),
			("204 No Content", String::new()),
		])
		.await;
		let client = ListenBrainzClient::with_base_url(url);
		let read = || client.album_list("alice", Some("token"), "recent", 10);
		read().await.expect("first read");
		let track = ScrobbleTrack {
			track: "C".into(),
			artist: "A".into(),
			album: Some("B".into()),
			duration: None,
			timestamp: 123,
		};
		client.scrobble("token", &[track]).await.expect("scrobble");
		read().await.expect("after scrobble");
		client.validate_token(" token ").await.expect("relink");
		read().await.expect("after relink");
		assert_eq!(server.await.expect("requests").len(), 5);
	}

	#[tokio::test]
	async fn test_recent_tracks_deduplicates_and_filters() {
		let (base_url, _handle) = spawn_mock_server(vec![(
			"200 OK",
			r#"{
				"payload": {
					"listens": [
						{"track_metadata": {"artist_name": "Artist A", "release_name": "Album 1", "track_name": "  Song A  "}},
						{"track_metadata": {"artist_name": "Artist A", "release_name": "Album 1"}},
						{"track_metadata": {"artist_name": "Artist B"}},
						{"track_metadata": {"artist_name": "Artist C", "release_name": ""}},
						{"track_metadata": {"artist_name": "Artist C", "track_name": "Song C"}},
						{"track_metadata": {"artist_name": "Artist C", "track_name": "Song C"}},
						{"track_metadata": {"artist_name": "Artist D", "release_name": "Album 2", "track_name": "   "}},
						{"track_metadata": {"artist_name": "Artist E", "release_name": "Album 3"}}
					]
				}
			}"#
			.to_string(),
		)])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let albums = client
			.recent_tracks("alice", None, 3)
			.await
			.expect("recent tracks");
		assert_eq!(
			albums,
			vec![
				ListenBrainzAlbum {
					track: Some("Song A".into()),
					artist: "Artist A".to_string(),
					album: "Album 1".to_string(),
				},
				ListenBrainzAlbum {
					track: Some("Song C".into()),
					artist: "Artist C".to_string(),
					album: String::new(),
				},
				ListenBrainzAlbum {
					track: None,
					artist: "Artist D".to_string(),
					album: "Album 2".to_string(),
				},
			]
		);
	}

	#[tokio::test]
	async fn test_now_playing_and_scrobble_requests() {
		let (base_url, handle) = spawn_mock_server(vec![
			("200 OK", r#"{"status":"ok"}"#.to_string()),
			("200 OK", r#"{"status":"ok"}"#.to_string()),
			("200 OK", r#"{"status":"ok"}"#.to_string()),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		client
			.now_playing(
				"user-tok",
				"Track 1",
				"Artist 1",
				Some("Album 1"),
				Some(180),
			)
			.await
			.expect("now playing");

		client
			.scrobble(
				"user-tok",
				&[ScrobbleTrack {
					track: "Track 1".to_string(),
					artist: "Artist 1".to_string(),
					album: Some("Album 1".to_string()),
					duration: Some(180),
					timestamp: 1_700_000_000,
				}],
			)
			.await
			.expect("single scrobble");

		client
			.scrobble(
				"user-tok",
				&[
					ScrobbleTrack {
						track: "T1".to_string(),
						artist: "A1".to_string(),
						album: None,
						duration: None,
						timestamp: 1_700_000_000,
					},
					ScrobbleTrack {
						track: "T2".to_string(),
						artist: "A2".to_string(),
						album: Some("Al2".to_string()),
						duration: Some(90),
						timestamp: 1_700_000_120,
					},
				],
			)
			.await
			.expect("import scrobble");

		let recorded = handle.await.expect("mock server task");
		for (headers, _) in &recorded {
			assert!(headers.contains("POST /1/submit-listens"));
			assert!(
				headers
					.to_ascii_lowercase()
					.contains("authorization: token user-tok")
			);
		}

		let body0: serde_json::Value = serde_json::from_str(&recorded[0].1).unwrap();
		assert_eq!(body0["listen_type"], "playing_now");
		assert!(body0["payload"][0].get("listened_at").is_none());
		assert_eq!(
			body0["payload"][0]["track_metadata"]["additional_info"]["duration_ms"],
			180_000
		);

		let body1: serde_json::Value = serde_json::from_str(&recorded[1].1).unwrap();
		assert_eq!(body1["listen_type"], "single");
		assert_eq!(body1["payload"][0]["listened_at"], 1_700_000_000);

		let body2: serde_json::Value = serde_json::from_str(&recorded[2].1).unwrap();
		assert_eq!(body2["listen_type"], "import");
		assert_eq!(body2["payload"].as_array().unwrap().len(), 2);
	}

	#[tokio::test]
	async fn test_fresh_releases_sorts_newest_first_and_deduplicates() {
		let (base_url, handle) = spawn_mock_server(vec![
			(
				"200 OK",
				r#"{
					"payload": {
						"releases": [
							{"artist_credit_name": "Older Artist", "release_name": "Old Album", "release_date": "2026-09-11", "confidence": 500},
							{"artist_credit_name": "Tie Low", "release_name": "Album Low", "release_date": "2026-12-07", "confidence": 10},
							{"artist_credit_name": "Tie High", "release_name": "Album High", "release_date": "2026-12-07", "confidence": 90},
							{"artist_credit_name": "Tie High", "release_name": "Album High", "release_date": "2026-12-07", "confidence": 5},
							{"artist_credit_name": "   ", "release_name": "Missing Artist", "release_date": "2026-12-09", "confidence": 99},
							{"artist_credit_name": "No Album", "release_name": "", "release_date": "2026-12-09", "confidence": 99}
						]
					}
				}"#
				.to_string(),
			),
			("204 No Content", String::new()),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let albums = client
			.fresh_releases("alice", Some("tok"), 10)
			.await
			.expect("fresh releases 200");
		assert_eq!(
			albums,
			vec![
				ListenBrainzAlbum {
					track: None,
					artist: "Tie High".to_string(),
					album: "Album High".to_string(),
				},
				ListenBrainzAlbum {
					track: None,
					artist: "Tie Low".to_string(),
					album: "Album Low".to_string(),
				},
				ListenBrainzAlbum {
					track: None,
					artist: "Older Artist".to_string(),
					album: "Old Album".to_string(),
				},
			]
		);

		let empty = client
			.fresh_releases("bob", None, 10)
			.await
			.expect("fresh releases 204");
		assert!(empty.is_empty());

		let recorded = handle.await.expect("mock server task");
		assert!(recorded[0].0.contains("/1/user/alice/fresh_releases"));
		assert!(recorded[0].0.contains("sort=release_date"));
		assert!(recorded[0].0.contains("past=true"));
		assert!(recorded[0].0.contains("future=false"));
		assert!(recorded[0].0.contains("days=90"));
	}

	#[tokio::test]
	async fn test_scrobble_and_now_playing_skip_empty_metadata() {
		let (base_url, handle) =
			spawn_mock_server(vec![("200 OK", r#"{"status":"ok"}"#.to_string())]).await;

		let client = ListenBrainzClient::with_base_url(base_url);
		client
			.now_playing("tok", "Track", "   ", None, None)
			.await
			.expect("empty artist now_playing should be skipped");
		client
			.now_playing("tok", "   ", "Artist", None, None)
			.await
			.expect("empty track now_playing should be skipped");

		client
			.scrobble(
				"tok",
				&[
					ScrobbleTrack {
						track: "Track 1".to_string(),
						artist: "".to_string(),
						album: None,
						duration: None,
						timestamp: 1_700_000_000,
					},
					ScrobbleTrack {
						track: "  Valid Track  ".to_string(),
						artist: "  Valid Artist  ".to_string(),
						album: Some("Album".to_string()),
						duration: Some(120),
						timestamp: 1_700_000_100,
					},
				],
			)
			.await
			.expect("scrobble should filter empty and submit valid single");

		let recorded = handle.await.expect("mock server task");
		assert_eq!(recorded.len(), 1);
		let body: serde_json::Value = serde_json::from_str(&recorded[0].1).unwrap();
		assert_eq!(body["listen_type"], "single");
		assert_eq!(
			body["payload"][0]["track_metadata"]["track_name"],
			"Valid Track"
		);
		assert_eq!(
			body["payload"][0]["track_metadata"]["artist_name"],
			"Valid Artist"
		);
	}

	#[test]
	fn test_api_error_truncates_non_json_body() {
		let long_html = format!("<html>{}</html>", "x".repeat(300));
		let err = ListenBrainzClient::api_error_from_response(
			reqwest::StatusCode::BAD_GATEWAY,
			&long_html,
		);
		match err {
			ListenBrainzError::Api(code, msg) => {
				assert_eq!(code, 502);
				assert!(msg.ends_with("..."));
				assert_eq!(msg.chars().count(), 203);
			}
			other => panic!("Unexpected error variant: {other:?}"),
		}
	}

	#[tokio::test]
	async fn test_borrowed_deserialization_handles_escaped_strings_and_pagination() {
		let (base_url, _handle) = spawn_mock_server(vec![
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			("204 No Content", String::new()),
			(
				"200 OK",
				r#"{
					"payload": {
						"listens": [
							{"track_metadata": {"artist_name": "AC\/DC", "release_name": "Back \"In\" Black"}},
							{"track_metadata": {"artist_name": "AC/DC", "release_name": "Back \"In\" Black"}},
							{"track_metadata": {"artist_name": "  Bj\u00f6rk  ", "release_name": "  Homogenic  "}}
						]
					}
				}"#
				.to_string(),
			),
		])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let albums = client
			.top_albums("alice", None, 2, Some(0))
			.await
			.expect("escaped listens fallback");
		assert_eq!(
			albums,
			vec![
				ListenBrainzAlbum {
					track: None,
					artist: "AC/DC".to_string(),
					album: r#"Back "In" Black"#.to_string(),
				},
				ListenBrainzAlbum {
					track: None,
					artist: "Björk".to_string(),
					album: "Homogenic".to_string(),
				},
			]
		);
	}
}
