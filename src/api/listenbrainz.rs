use crate::api::ui::render_user_update;
use crate::tidal::manager::TidalClientManager;
use crate::util::http_client;
use crate::util::session::{StatusMessage, extract_user_id, set_flash};
use actix_session::Session;
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use rand::RngExt;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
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
}

pub struct ScrobbleTrack {
	pub track: String,
	pub artist: String,
	pub album: Option<String>,
	pub duration: Option<i64>,
	pub timestamp: i64,
}

pub struct ListenBrainzClient {
	base_url: String,
	prefer_ipv4: AtomicBool,
}

pub static LISTENBRAINZ_CLIENT: LazyLock<ListenBrainzClient> =
	LazyLock::new(ListenBrainzClient::from_env);

static IPV4_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
	let builder = reqwest::Client::builder()
		.timeout(Duration::from_secs(30))
		.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

	#[cfg(debug_assertions)]
	let builder = builder.danger_accept_invalid_certs(true);

	builder.build().unwrap_or_default()
});

impl ListenBrainzClient {
	fn from_env() -> Self {
		let base_url = std::env::var("LISTENBRAINZ_API_URL")
			.ok()
			.map(|s| s.trim().trim_end_matches('/').to_string())
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| DEFAULT_API_URL.to_string());
		Self {
			base_url,
			prefer_ipv4: AtomicBool::new(false),
		}
	}

	#[cfg(test)]
	pub fn with_base_url(base_url: impl Into<String>) -> Self {
		let base_url = base_url.into().trim().trim_end_matches('/').to_string();
		Self {
			base_url: if base_url.is_empty() {
				DEFAULT_API_URL.to_string()
			} else {
				base_url
			},
			prefer_ipv4: AtomicBool::new(false),
		}
	}

	async fn send_with_fallback<F>(&self, build: F) -> Result<reqwest::Response, reqwest::Error>
	where
		F: Fn(&reqwest::Client) -> reqwest::RequestBuilder,
	{
		let use_ipv4_first = self.prefer_ipv4.load(Ordering::Relaxed);
		let default_client = http_client();
		let (primary, secondary) = if use_ipv4_first {
			(&*IPV4_HTTP_CLIENT, &default_client)
		} else {
			(&default_client, &*IPV4_HTTP_CLIENT)
		};

		match build(primary).send().await {
			Ok(resp) => Ok(resp),
			Err(err) if err.is_connect() || err.is_request() => {
				match build(secondary).send().await {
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
		let message = serde_json::from_str::<serde_json::Value>(body_text)
			.ok()
			.and_then(|v| {
				v.get("error")
					.or_else(|| v.get("message"))
					.and_then(|m| m.as_str())
					.map(ToString::to_string)
			})
			.filter(|m| !m.trim().is_empty())
			.unwrap_or_else(|| {
				let trimmed = body_text.trim();
				if trimmed.is_empty() {
					status
						.canonical_reason()
						.unwrap_or("HTTP error")
						.to_string()
				} else if trimmed.chars().count() > 200 {
					let prefix: String = trimmed.chars().take(200).collect();
					format!("{prefix}...")
				} else {
					trimmed.to_string()
				}
			});
		ListenBrainzError::Api(status.as_u16(), message)
	}

	pub async fn validate_token(&self, token: &str) -> Result<String, ListenBrainzError> {
		let token = token.trim();
		if token.is_empty() {
			return Err(ListenBrainzError::InvalidToken);
		}

		let url = format!("{}/1/validate-token", self.base_url);
		let auth_header = format!("Token {token}");
		let res = self
			.send_with_fallback(|client| client.get(&url).header("Authorization", &auth_header))
			.await?;
		let status = res.status();
		if matches!(status.as_u16(), 400 | 401) {
			return Err(ListenBrainzError::InvalidToken);
		}
		let body_text = res.text().await?;
		if !status.is_success() {
			return Err(Self::api_error_from_response(status, &body_text));
		}

		let parsed: ValidateTokenResponse = serde_json::from_str(&body_text)?;
		if parsed.valid
			&& let Some(user_name) = parsed.user_name
		{
			let trimmed = user_name.trim();
			if !trimmed.is_empty() {
				return Ok(trimmed.to_string());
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
		let mut query = vec![("range", range.to_string()), ("count", limit.to_string())];
		if let Some(offset) = offset {
			query.push(("offset", offset.to_string()));
		}

		let auth_header = token
			.map(str::trim)
			.filter(|t| !t.is_empty())
			.map(|t| format!("Token {t}"));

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
		let body_text = res.text().await?;
		if !status.is_success() {
			return Err(Self::api_error_from_response(status, &body_text));
		}

		let parsed: StatsReleasesResponse = serde_json::from_str(&body_text)?;
		let albums: Vec<_> = parsed
			.payload
			.releases
			.into_iter()
			.filter_map(|entry| {
				let artist = entry.artist_name.trim().to_string();
				let album = entry.release_name.trim().to_string();
				if artist.is_empty() || album.is_empty() {
					None
				} else {
					Some(ListenBrainzAlbum { artist, album })
				}
			})
			.collect();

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

	async fn fetch_user_listens(
		&self,
		username: &str,
		token: Option<&str>,
		count: u32,
	) -> Result<Vec<ListenBrainzAlbum>, ListenBrainzError> {
		let url = format!(
			"{}/1/user/{}/listens",
			self.base_url,
			urlencoding::encode(username)
		);
		let auth_header = token
			.map(str::trim)
			.filter(|t| !t.is_empty())
			.map(|t| format!("Token {t}"));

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
			return Ok(Vec::new());
		}
		let body_text = res.text().await?;
		if !status.is_success() {
			return Err(Self::api_error_from_response(status, &body_text));
		}

		let parsed: UserListensResponse = serde_json::from_str(&body_text)?;
		let albums: Vec<_> = parsed
			.payload
			.listens
			.into_iter()
			.filter_map(|listen| {
				let artist = listen.track_metadata.artist_name.trim().to_string();
				let album = listen.track_metadata.release_name?.trim().to_string();
				if artist.is_empty() || album.is_empty() {
					None
				} else {
					Some(ListenBrainzAlbum { artist, album })
				}
			})
			.collect();

		tracing::debug!(
			username = %username,
			count,
			returned = albums.len(),
			url = %url,
			"Fetched ListenBrainz user listens"
		);

		Ok(albums)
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

		let listens = self.fetch_user_listens(username, token, 1000).await?;
		let mut counts: HashMap<ListenBrainzAlbum, (usize, usize)> = HashMap::new();
		for (idx, album) in listens.into_iter().enumerate() {
			counts
				.entry(album)
				.and_modify(|(count, _)| *count += 1)
				.or_insert((1, idx));
		}

		let mut ranked: Vec<_> = counts.into_iter().collect();
		ranked.sort_unstable_by(|(_, (count_a, first_a)), (_, (count_b, first_b))| {
			count_b.cmp(count_a).then_with(|| first_a.cmp(first_b))
		});

		let result: Vec<_> = ranked
			.into_iter()
			.skip(offset.unwrap_or(0) as usize)
			.take(limit as usize)
			.map(|(album, _)| album)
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

		let mut albums = if let Some((range, mut albums, total_release_count)) = self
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
			albums
		} else {
			let listens = self.fetch_user_listens(username, token, 1000).await?;
			dedupe_albums(listens, None)
		};

		albums.shuffle(&mut rand::rng());
		albums.truncate(limit as usize);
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
		let fetch_count = limit.saturating_mul(4).clamp(50, 1000);
		let listens = self
			.fetch_user_listens(username, token, fetch_count)
			.await?;
		let albums = dedupe_albums(listens, Some(limit as usize));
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
		let auth_header = token
			.map(str::trim)
			.filter(|t| !t.is_empty())
			.map(|t| format!("Token {t}"));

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
		let body_text = res.text().await?;
		if !status.is_success() {
			return Err(Self::api_error_from_response(status, &body_text));
		}

		let parsed: FreshReleasesResponse = serde_json::from_str(&body_text)?;
		let mut entries: Vec<_> = parsed
			.payload
			.releases
			.into_iter()
			.filter_map(|entry| {
				let artist = entry.artist_credit_name.trim().to_string();
				let album = entry.release_name.trim().to_string();
				if artist.is_empty() || album.is_empty() {
					None
				} else {
					Some((
						entry.release_date,
						entry.confidence.unwrap_or(0),
						ListenBrainzAlbum { artist, album },
					))
				}
			})
			.collect();

		entries.sort_unstable_by(|(date_a, conf_a, _), (date_b, conf_b, _)| {
			date_b.cmp(date_a).then_with(|| conf_b.cmp(conf_a))
		});

		let albums = entries.into_iter().map(|(_, _, album)| album).collect();
		let albums = dedupe_albums(albums, Some(limit as usize));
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

		let payload = SubmitListensRequest {
			listen_type: "playing_now",
			payload: vec![build_listen_payload(None, track, artist, album, duration)],
		};
		self.submit_listens(token, &payload).await
	}

	pub async fn scrobble(
		&self,
		token: &str,
		tracks: &[ScrobbleTrack],
	) -> Result<(), ListenBrainzError> {
		let valid_tracks: Vec<_> = tracks
			.iter()
			.filter_map(|t| {
				let track = t.track.trim();
				let artist = t.artist.trim();
				if track.is_empty() || artist.is_empty() {
					tracing::debug!(
						"Skipping ListenBrainz scrobble entry due to empty track or artist"
					);
					None
				} else {
					Some((track, artist, t.album.as_deref(), t.duration, t.timestamp))
				}
			})
			.collect();

		for chunk in valid_tracks.chunks(MAX_LISTENS_PER_REQUEST) {
			let listen_type = if chunk.len() == 1 { "single" } else { "import" };
			let items = chunk
				.iter()
				.map(|&(track, artist, album, duration, timestamp)| {
					build_listen_payload(Some(timestamp), track, artist, album, duration)
				})
				.collect();
			let payload = SubmitListensRequest {
				listen_type,
				payload: items,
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
		let token = token.trim();
		if token.is_empty() {
			return Err(ListenBrainzError::InvalidToken);
		}

		let url = format!("{}/1/submit-listens", self.base_url);
		let auth_header = format!("Token {token}");
		let res = self
			.send_with_fallback(|client| {
				client
					.post(&url)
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
		Ok(())
	}
}

fn dedupe_albums(listens: Vec<ListenBrainzAlbum>, max: Option<usize>) -> Vec<ListenBrainzAlbum> {
	let capacity = max.unwrap_or(listens.len());
	let mut seen = HashSet::with_capacity(capacity);
	let mut albums = Vec::with_capacity(capacity);

	for item in listens {
		if max.is_some_and(|limit| albums.len() >= limit) {
			break;
		}
		if seen.insert(item.clone()) {
			albums.push(item);
		}
	}

	albums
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

#[derive(Debug, Deserialize)]
struct ValidateTokenResponse {
	#[serde(default)]
	valid: bool,
	user_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StatsReleasesResponse {
	payload: StatsReleasesPayload,
}

#[derive(Debug, Deserialize)]
struct StatsReleasesPayload {
	#[serde(default)]
	releases: Vec<StatsReleaseEntry>,
	#[serde(default)]
	total_release_count: u32,
}

#[derive(Debug, Deserialize)]
struct StatsReleaseEntry {
	#[serde(default)]
	artist_name: String,
	#[serde(default)]
	release_name: String,
}

#[derive(Debug, Deserialize)]
struct FreshReleasesResponse {
	payload: FreshReleasesPayload,
}

#[derive(Debug, Deserialize)]
struct FreshReleasesPayload {
	#[serde(default)]
	releases: Vec<FreshReleaseEntry>,
}

#[derive(Debug, Deserialize)]
struct FreshReleaseEntry {
	#[serde(default)]
	artist_credit_name: String,
	#[serde(default)]
	release_name: String,
	#[serde(default)]
	release_date: String,
	#[serde(default)]
	confidence: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct UserListensResponse {
	payload: UserListensPayload,
}

#[derive(Debug, Deserialize)]
struct UserListensPayload {
	#[serde(default)]
	listens: Vec<UserListenEntry>,
}

#[derive(Debug, Deserialize)]
struct UserListenEntry {
	track_metadata: ListenTrackMetadata,
}

#[derive(Debug, Deserialize)]
struct ListenTrackMetadata {
	#[serde(default)]
	artist_name: String,
	release_name: Option<String>,
}

#[derive(Debug, Serialize)]
struct SubmitListensRequest<'a> {
	listen_type: &'a str,
	payload: Vec<SubmitListenItem<'a>>,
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
		return HttpResponse::Unauthorized().json(serde_json::json!({
			"error": "Unauthorized"
		}));
	};

	let body = body.into_inner();
	if !manager
		.db
		.verify_user_ownership(&body.username, &tidal_user_id)
		.await
		.unwrap_or(false)
	{
		return HttpResponse::Forbidden().json(serde_json::json!({
			"error": "User not found or does not belong to this Tidal account"
		}));
	}

	if let Err(error) = manager.db.unlink_listenbrainz_account(&body.username).await {
		tracing::error!(error = %error, "Failed to unlink ListenBrainz account");
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"error": "Failed to unlink ListenBrainz account"
		}));
	}

	HttpResponse::Ok().json(serde_json::json!({ "success": true }))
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
	let status = if !manager
		.db
		.verify_user_ownership(&form.username, &tidal_user_id)
		.await
		.unwrap_or(false)
	{
		StatusMessage::Error("User not found or does not belong to this Tidal account".into())
	} else if manager
		.db
		.unlink_listenbrainz_account(&form.username)
		.await
		.is_ok()
	{
		StatusMessage::Success(format!(
			"ListenBrainz account unlinked for \"{}\"",
			form.username
		))
	} else {
		StatusMessage::Error("Failed to unlink ListenBrainz account".into())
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
		let now_playing = SubmitListensRequest {
			listen_type: "playing_now",
			payload: vec![build_listen_payload(
				None,
				"Track One",
				"Artist One",
				Some("  "),
				Some(0),
			)],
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

		let single = SubmitListensRequest {
			listen_type: "single",
			payload: vec![build_listen_payload(
				Some(1_700_000_000),
				"Track Two",
				"Artist Two",
				Some("Album Two"),
				Some(213),
			)],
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

		let import = SubmitListensRequest {
			listen_type: "import",
			payload: vec![
				build_listen_payload(Some(100), "T1", "A1", None, Some(10)),
				build_listen_payload(Some(200), "T2", "A2", Some("Al2"), None),
			],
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
					artist: "Boards of Canada".to_string(),
					album: "Geogaddi".to_string(),
				},
				ListenBrainzAlbum {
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
					artist: "Artist B".to_string(),
					album: "Album 2".to_string(),
				},
				ListenBrainzAlbum {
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
					artist: "Artist A".to_string(),
					album: "Album 1".to_string(),
				},
				ListenBrainzAlbum {
					artist: "Artist B".to_string(),
					album: "Album 2".to_string(),
				},
			]
		);
	}

	#[tokio::test]
	async fn test_recent_tracks_deduplicates_and_filters() {
		let (base_url, _handle) = spawn_mock_server(vec![(
			"200 OK",
			r#"{
				"payload": {
					"listens": [
						{"track_metadata": {"artist_name": "Artist A", "release_name": "Album 1"}},
						{"track_metadata": {"artist_name": "Artist A", "release_name": "Album 1"}},
						{"track_metadata": {"artist_name": "Artist B"}},
						{"track_metadata": {"artist_name": "Artist C", "release_name": ""}},
						{"track_metadata": {"artist_name": "Artist D", "release_name": "Album 2"}},
						{"track_metadata": {"artist_name": "Artist E", "release_name": "Album 3"}}
					]
				}
			}"#
			.to_string(),
		)])
		.await;

		let client = ListenBrainzClient::with_base_url(base_url);
		let albums = client
			.recent_tracks("alice", None, 2)
			.await
			.expect("recent tracks");
		assert_eq!(
			albums,
			vec![
				ListenBrainzAlbum {
					artist: "Artist A".to_string(),
					album: "Album 1".to_string(),
				},
				ListenBrainzAlbum {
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
					artist: "Tie High".to_string(),
					album: "Album High".to_string(),
				},
				ListenBrainzAlbum {
					artist: "Tie Low".to_string(),
					album: "Album Low".to_string(),
				},
				ListenBrainzAlbum {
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
}
