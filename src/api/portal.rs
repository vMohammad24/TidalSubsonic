use std::collections::HashSet;
use std::sync::LazyLock;

use actix_web::cookie::{Cookie, SameSite, time::Duration as CookieDuration};
use actix_web::http::header;
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use askama::Template;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::api::listenbrainz::{LISTENBRAINZ_CLIENT, ListenBrainzError};
use crate::db::{BlockedEntity, BlockedEntityKind, DbManager};
use crate::tidal::api::TidalApi;
use crate::tidal::manager::TidalClientManager;
use crate::tidal::models::entities::{Album, Artist, Track};
use crate::util::crypto;
use crate::util::rate_limit::{RateLimiter, client_peer_key_buf};
use crate::util::session::{SessionTokenHash, generate_session_token, is_secure_request};

const SESSION_COOKIE: &str = "tss_portal_session";
static LOGIN_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(5, 5 * 60));
static LOGIN_IP_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(20, 5 * 60));
static LB_LINK_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(10, 60));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortalNotice {
	Blocked,
	Unblocked,
	ListenBrainzLinked,
	ListenBrainzUnlinked,
	ListenBrainzScrobblingEnabled,
	ListenBrainzScrobblingDisabled,
}

impl PortalNotice {
	fn from_code(code: &str) -> Option<Self> {
		match code {
			"blocked" => Some(Self::Blocked),
			"unblocked" => Some(Self::Unblocked),
			"listenbrainz_linked" => Some(Self::ListenBrainzLinked),
			"listenbrainz_unlinked" => Some(Self::ListenBrainzUnlinked),
			"listenbrainz_scrobbling_enabled" => Some(Self::ListenBrainzScrobblingEnabled),
			"listenbrainz_scrobbling_disabled" => Some(Self::ListenBrainzScrobblingDisabled),
			_ => None,
		}
	}

	fn message(self) -> &'static str {
		match self {
			Self::Blocked => "Content blocked",
			Self::Unblocked => "Content unblocked",
			Self::ListenBrainzLinked => "ListenBrainz account linked",
			Self::ListenBrainzUnlinked => "ListenBrainz account unlinked",
			Self::ListenBrainzScrobblingEnabled => "ListenBrainz scrobbling enabled",
			Self::ListenBrainzScrobblingDisabled => "ListenBrainz scrobbling disabled",
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortalError {
	InvalidKind,
	TidalUnavailable,
	NotFound,
	BlockFailed,
	UnblockFailed,
	InvalidListenBrainzToken,
	ListenBrainzUnavailable,
	ListenBrainzLinkFailed,
	ListenBrainzUnlinkFailed,
	ListenBrainzScrobbleToggleFailed,
	RateLimited,
}

impl PortalError {
	fn from_code(code: &str) -> Option<Self> {
		match code {
			"invalid_kind" => Some(Self::InvalidKind),
			"tidal_unavailable" => Some(Self::TidalUnavailable),
			"not_found" => Some(Self::NotFound),
			"block_failed" => Some(Self::BlockFailed),
			"unblock_failed" => Some(Self::UnblockFailed),
			"invalid_listenbrainz_token" => Some(Self::InvalidListenBrainzToken),
			"listenbrainz_unavailable" => Some(Self::ListenBrainzUnavailable),
			"listenbrainz_link_failed" => Some(Self::ListenBrainzLinkFailed),
			"listenbrainz_unlink_failed" => Some(Self::ListenBrainzUnlinkFailed),
			"listenbrainz_scrobble_toggle_failed" => Some(Self::ListenBrainzScrobbleToggleFailed),
			"rate_limited" => Some(Self::RateLimited),
			_ => None,
		}
	}

	fn message(self) -> &'static str {
		match self {
			Self::InvalidKind => "Invalid content type",
			Self::TidalUnavailable => "Tidal is temporarily unavailable",
			Self::NotFound => "Content was not found",
			Self::BlockFailed => "Could not block content",
			Self::UnblockFailed => "Could not unblock content",
			Self::InvalidListenBrainzToken => "Invalid ListenBrainz user token",
			Self::ListenBrainzUnavailable => "Could not verify token with ListenBrainz",
			Self::ListenBrainzLinkFailed => "Could not save ListenBrainz link",
			Self::ListenBrainzUnlinkFailed => "Could not unlink ListenBrainz account",
			Self::ListenBrainzScrobbleToggleFailed => {
				"Could not update ListenBrainz scrobbling setting"
			}
			Self::RateLimited => "Too many attempts, please try again shortly",
		}
	}
}

#[derive(Template)]
#[template(path = "portal_login.html")]
struct PortalLoginTemplate {
	error: bool,
}

#[derive(Debug, Clone)]
struct PortalItem {
	kind: BlockedEntityKind,
	id: i64,
	title: String,
	subtitle: String,
	image_url: Option<String>,
	blocked: bool,
}

impl PortalItem {
	fn artist(api: &TidalApi, artist: &Artist) -> Self {
		Self {
			kind: BlockedEntityKind::Artist,
			id: artist.id,
			title: artist.name.clone(),
			subtitle: String::new(),
			image_url: image_url(api, artist.picture.as_deref()),
			blocked: false,
		}
	}

	fn album(api: &TidalApi, album: &Album) -> Self {
		let artist_name = album
			.artist
			.as_ref()
			.map(|artist| artist.name.as_str())
			.filter(|name| !name.is_empty())
			.or_else(|| {
				album
					.artists
					.as_deref()
					.and_then(|artists| artists.first())
					.map(|artist| artist.name.as_str())
			})
			.unwrap_or_default()
			.to_owned();
		let img = image_url(api, album.cover.as_deref());
		Self {
			kind: BlockedEntityKind::Album,
			id: album.id,
			title: album.title.clone(),
			subtitle: artist_name,
			image_url: img,
			blocked: false,
		}
	}

	fn track(api: &TidalApi, track: &Track) -> Self {
		let artist_name = if !track.artist.name.is_empty() {
			track.artist.name.as_str()
		} else if let Some(first) = track.artists.first() {
			first.name.as_str()
		} else {
			""
		};
		let album_title = track.album.title.as_str();
		let subtitle = match (artist_name.is_empty(), album_title.is_empty()) {
			(false, false) => {
				let mut out = String::with_capacity(artist_name.len() + 3 + album_title.len());
				out.push_str(artist_name);
				out.push_str(" · ");
				out.push_str(album_title);
				out
			}
			(false, true) => artist_name.to_owned(),
			(true, false) => album_title.to_owned(),
			(true, true) => String::new(),
		};
		let img = image_url(api, track.album.cover.as_deref());
		Self {
			kind: BlockedEntityKind::Track,
			id: track.id,
			title: track.title.clone(),
			subtitle,
			image_url: img,
			blocked: false,
		}
	}
}

#[derive(Debug, Default)]
struct SearchResults {
	artists: Vec<PortalItem>,
	albums: Vec<PortalItem>,
	tracks: Vec<PortalItem>,
}

impl SearchResults {
	fn is_empty(&self) -> bool {
		self.artists.is_empty() && self.albums.is_empty() && self.tracks.is_empty()
	}

	fn total(&self) -> usize {
		self.artists.len() + self.albums.len() + self.tracks.len()
	}

	fn mark_blocked(&mut self, blocked_set: &HashSet<(BlockedEntityKind, i64)>) {
		for item in self
			.artists
			.iter_mut()
			.chain(self.albums.iter_mut())
			.chain(self.tracks.iter_mut())
		{
			item.blocked = blocked_set.contains(&(item.kind, item.id));
		}
	}
}

#[derive(Debug, Clone, Copy)]
struct RecentEntityRef {
	id: i64,
	blocked: bool,
}

#[derive(Debug, Clone)]
struct RecentItem {
	track: PortalItem,
	album: RecentEntityRef,
	artist: RecentEntityRef,
	played_at: DateTime<Utc>,
}

impl RecentItem {
	fn new(api: &TidalApi, track: &Track, played_at: DateTime<Utc>) -> Self {
		let album_id = track.album.id;
		let artist_id = track.artist.id;
		Self {
			track: PortalItem::track(api, track),
			album: RecentEntityRef {
				id: album_id,
				blocked: false,
			},
			artist: RecentEntityRef {
				id: artist_id,
				blocked: false,
			},
			played_at,
		}
	}
}

#[derive(Template)]
#[template(path = "portal.html")]
struct PortalTemplate<'a> {
	username: String,
	listenbrainz_username: Option<String>,
	listenbrainz_scrobble_enabled: bool,
	query: &'a str,
	notice: Option<&'static str>,
	error: Option<&'static str>,
	results: SearchResults,
	recent: Vec<RecentItem>,
	blocked: Vec<BlockedEntity>,
}

#[derive(Deserialize)]
struct LoginForm {
	username: String,
	password: String,
}

#[derive(Deserialize)]
struct SearchQuery {
	#[serde(default)]
	q: String,
	#[serde(default)]
	notice: Option<String>,
	#[serde(default)]
	error: Option<String>,
}

#[derive(Deserialize)]
struct BlockForm {
	kind: String,
	id: i64,
}

#[derive(Deserialize)]
struct ListenBrainzLinkForm {
	token: String,
}

#[derive(Deserialize)]
struct ListenBrainzScrobbleForm {
	#[serde(default)]
	enabled: Option<String>,
}

fn render<T: Template>(template: &T) -> HttpResponse {
	match template.render() {
		Ok(html) => HttpResponse::Ok()
			.insert_header((header::CONTENT_TYPE, "text/html; charset=utf-8"))
			.insert_header((header::CACHE_CONTROL, "no-store"))
			.body(html),
		Err(error) => {
			tracing::error!(%error, "Failed to render portal template");
			HttpResponse::InternalServerError().finish()
		}
	}
}

fn redirect(location: &str) -> HttpResponse {
	HttpResponse::SeeOther()
		.insert_header((header::LOCATION, location))
		.insert_header((header::CACHE_CONTROL, "no-store"))
		.finish()
}

fn build_client_key(peer_key: &str, username: &str) -> String {
	let trimmed = username.trim();
	let mut key = String::with_capacity(peer_key.len() + 1 + trimmed.len());
	key.push_str(peer_key);
	key.push('\0');
	for ch in trimmed.chars() {
		for lower in ch.to_lowercase() {
			key.push(lower);
		}
	}
	key
}

fn session_cookie(value: String, secure: bool) -> Cookie<'static> {
	Cookie::build(SESSION_COOKIE, value)
		.path("/portal")
		.http_only(true)
		.secure(secure)
		.same_site(SameSite::Strict)
		.max_age(CookieDuration::days(30))
		.finish()
}

fn expired_session_cookie(secure: bool) -> Cookie<'static> {
	let mut cookie = session_cookie(String::new(), secure);
	cookie.make_removal();
	cookie
}

async fn portal_user(req: &HttpRequest, db: &DbManager) -> Result<Option<String>, sqlx::Error> {
	let Some(cookie) = req.cookie(SESSION_COOKIE) else {
		return Ok(None);
	};
	let token_hash = SessionTokenHash::from_token(cookie.value());
	db.get_portal_session(token_hash.as_str()).await
}

async fn authenticated_portal_user(
	req: &HttpRequest,
	db: &DbManager,
) -> Result<String, HttpResponse> {
	match portal_user(req, db).await {
		Ok(Some(username)) => Ok(username),
		Ok(None) => Err(redirect("/portal/login")),
		Err(error) => {
			tracing::error!(%error, "Failed to load portal session");
			Err(HttpResponse::InternalServerError().finish())
		}
	}
}

async fn login_page(req: HttpRequest, db: web::Data<DbManager>) -> impl Responder {
	match portal_user(&req, &db).await {
		Ok(Some(_)) => redirect("/portal"),
		Ok(None) => render(&PortalLoginTemplate { error: false }),
		Err(error) => {
			tracing::error!(%error, "Failed to load portal session");
			HttpResponse::InternalServerError().finish()
		}
	}
}

async fn login(
	req: HttpRequest,
	form: web::Form<LoginForm>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let username = form.username.trim();
	if username.is_empty() || form.password.is_empty() {
		return render(&PortalLoginTemplate { error: true });
	}
	let peer_key = client_peer_key_buf(&req);
	if !LOGIN_IP_LIMITER.check_and_increment(peer_key.as_str()) {
		return render(&PortalLoginTemplate { error: true });
	}
	let key = build_client_key(peer_key.as_str(), username);
	if !LOGIN_LIMITER.check_and_increment(&key) {
		return render(&PortalLoginTemplate { error: true });
	}

	let authenticated = match db.get_user_details(username).await {
		Ok(Some((_, encrypted_password, _, _, _))) => {
			crypto::decrypt_and_compare(&encrypted_password, form.password.as_bytes())
				.unwrap_or(false)
		}
		_ => false,
	};
	if !authenticated {
		return render(&PortalLoginTemplate { error: true });
	}

	let session_token = generate_session_token();
	let token_hash = SessionTokenHash::from_token(&session_token);
	let expires_at = Utc::now() + chrono::Duration::days(30);
	if let Err(error) = db.delete_expired_portal_sessions().await {
		tracing::warn!(%error, "Failed to prune expired portal sessions");
	}
	if let Err(error) = db
		.save_portal_session(token_hash.as_str(), username, expires_at)
		.await
	{
		tracing::error!(%error, "Failed to create portal session");
		return HttpResponse::InternalServerError().finish();
	}
	LOGIN_LIMITER.clear(&key);
	let secure = is_secure_request(&req);
	HttpResponse::SeeOther()
		.insert_header((header::LOCATION, "/portal"))
		.insert_header((header::CACHE_CONTROL, "no-store"))
		.cookie(session_cookie(session_token, secure))
		.finish()
}

async fn logout(req: HttpRequest, db: web::Data<DbManager>) -> impl Responder {
	if let Some(cookie) = req.cookie(SESSION_COOKIE) {
		let token_hash = SessionTokenHash::from_token(cookie.value());
		if let Err(error) = db.delete_portal_session(token_hash.as_str()).await {
			tracing::warn!(%error, "Failed to delete portal session");
		}
	}
	let secure = is_secure_request(&req);
	HttpResponse::SeeOther()
		.insert_header((header::LOCATION, "/portal/login"))
		.insert_header((header::CACHE_CONTROL, "no-store"))
		.cookie(expired_session_cookie(secure))
		.finish()
}

fn image_url(api: &TidalApi, id: Option<&str>) -> Option<String> {
	id.map(|id| api.get_image_url(id, 160, 160))
}

async fn dashboard(
	req: HttpRequest,
	query: web::Query<SearchQuery>,
	db: web::Data<DbManager>,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let username = match authenticated_portal_user(&req, &db).await {
		Ok(username) => username,
		Err(response) => return response,
	};

	let session = match manager.get_client_for_subsonic_user(&username).await {
		Ok(session) => session,
		Err(error) => {
			tracing::warn!(%error, %username, "Portal could not open Tidal session");
			return HttpResponse::ServiceUnavailable().body("Tidal is temporarily unavailable");
		}
	};
	let api = TidalApi::new(session, true);
	let search_query = query.q.trim();

	let search_fut = async {
		if search_query.is_empty() {
			None
		} else {
			Some(
				api.search_music(search_query, 12, 0, true, true, true)
					.await,
			)
		}
	};
	let db_fut = async {
		tokio::try_join!(
			db.list_recent_scrobbles(&username, 12),
			db.list_blocked_entities(&username),
			db.get_listenbrainz_details(&username),
		)
	};
	let (search_res, db_res) = tokio::join!(search_fut, db_fut);

	let (recent_rows, blocked, lb_details) = match db_res {
		Ok(data) => data,
		Err(error) => {
			tracing::error!(%error, %username, "Failed to load portal data");
			return HttpResponse::InternalServerError().finish();
		}
	};

	let mut results = SearchResults::default();
	if let Some(res) = search_res {
		match res {
			Ok(search) => {
				results.artists = search
					.artists
					.iter()
					.flat_map(|v| &v.items)
					.map(|artist| PortalItem::artist(&api, artist))
					.collect();
				results.albums = search
					.albums
					.iter()
					.flat_map(|v| &v.items)
					.map(|album| PortalItem::album(&api, album))
					.collect();
				results.tracks = search
					.tracks
					.iter()
					.flat_map(|v| &v.items)
					.map(|track| PortalItem::track(&api, track))
					.collect();
			}
			Err(error) => tracing::warn!(%error, %username, "Portal search failed"),
		}
	}

	let (listenbrainz_username, listenbrainz_scrobble_enabled) = match lb_details {
		Some(link) => (Some(link.listenbrainz_username), link.scrobble_enabled),
		None => (None, false),
	};
	let mut blocked_set = HashSet::with_capacity(blocked.len());
	for entity in &blocked {
		if let Ok(id) = entity.entity_id.parse::<i64>() {
			blocked_set.insert((entity.entity_kind, id));
		}
	}

	results.mark_blocked(&blocked_set);

	let recent_ids = recent_rows
		.into_iter()
		.filter_map(|row| row.track_id.parse().ok().map(|id| (id, row.played_at)));
	let mut recent = crate::util::fetch_concurrently_iter(recent_ids, 12, |(id, played_at)| {
		let api = &api;
		async move {
			api.get_track_arc(id)
				.await
				.ok()
				.map(|track| RecentItem::new(api, &track, played_at))
		}
	})
	.await;
	for item in &mut recent {
		item.track.blocked = blocked_set.contains(&(item.track.kind, item.track.id));
		item.album.blocked = blocked_set.contains(&(BlockedEntityKind::Album, item.album.id));
		item.artist.blocked = blocked_set.contains(&(BlockedEntityKind::Artist, item.artist.id));
	}

	let notice = query
		.notice
		.as_deref()
		.and_then(PortalNotice::from_code)
		.map(PortalNotice::message);
	let error = query
		.error
		.as_deref()
		.and_then(PortalError::from_code)
		.map(PortalError::message);

	render(&PortalTemplate {
		username,
		listenbrainz_username,
		listenbrainz_scrobble_enabled,
		query: search_query,
		notice,
		error,
		results,
		recent,
		blocked,
	})
}

async fn block(
	req: HttpRequest,
	form: web::Form<BlockForm>,
	db: web::Data<DbManager>,
	manager: web::Data<TidalClientManager>,
) -> impl Responder {
	let username = match authenticated_portal_user(&req, &db).await {
		Ok(username) => username,
		Err(response) => return response,
	};

	let Ok(kind) = form.kind.parse::<BlockedEntityKind>() else {
		return redirect("/portal?error=invalid_kind");
	};
	let Ok(session) = manager.get_client_for_subsonic_user(&username).await else {
		return redirect("/portal?error=tidal_unavailable");
	};
	let api = TidalApi::new(session, true);
	let canonical = match kind {
		BlockedEntityKind::Artist => api
			.get_artist_arc(form.id)
			.await
			.map(|artist| PortalItem::artist(&api, &artist)),
		BlockedEntityKind::Album => api
			.get_album_arc(form.id)
			.await
			.map(|album| PortalItem::album(&api, &album)),
		BlockedEntityKind::Track => api
			.get_track_arc(form.id)
			.await
			.map(|track| PortalItem::track(&api, &track)),
	};
	let Ok(canonical) = canonical else {
		return redirect("/portal?error=not_found");
	};
	match db
		.block_entity(
			&username,
			kind,
			&form.id.to_string(),
			Some(&canonical.title),
			(!canonical.subtitle.is_empty()).then_some(canonical.subtitle.as_str()),
			canonical.image_url.as_deref(),
		)
		.await
	{
		Ok(_) => {
			crate::api::subsonic::visibility::invalidate_visibility_policy(&username);
			redirect("/portal?notice=blocked")
		}
		Err(error) => {
			tracing::error!(%error, %username, "Failed to block portal item");
			redirect("/portal?error=block_failed")
		}
	}
}

async fn unblock(
	req: HttpRequest,
	form: web::Form<BlockForm>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let username = match authenticated_portal_user(&req, &db).await {
		Ok(username) => username,
		Err(response) => return response,
	};

	let Ok(kind) = form.kind.parse::<BlockedEntityKind>() else {
		return redirect("/portal?error=invalid_kind");
	};
	match db
		.unblock_entity(&username, kind, &form.id.to_string())
		.await
	{
		Ok(_) => {
			crate::api::subsonic::visibility::invalidate_visibility_policy(&username);
			redirect("/portal?notice=unblocked")
		}
		Err(error) => {
			tracing::error!(%error, %username, "Failed to unblock portal item");
			redirect("/portal?error=unblock_failed")
		}
	}
}

async fn link_listenbrainz(
	req: HttpRequest,
	form: web::Form<ListenBrainzLinkForm>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let username = match authenticated_portal_user(&req, &db).await {
		Ok(username) => username,
		Err(response) => return response,
	};

	if !LB_LINK_LIMITER.check_and_increment(&username) {
		return redirect("/portal?error=rate_limited");
	}

	let token = form.token.trim();
	let lb_username = match LISTENBRAINZ_CLIENT.validate_token(token).await {
		Ok(lb_username) => lb_username,
		Err(ListenBrainzError::InvalidToken) => {
			return redirect("/portal?error=invalid_listenbrainz_token");
		}
		Err(error) => {
			tracing::warn!(%error, %username, "Failed to verify ListenBrainz token");
			return redirect("/portal?error=listenbrainz_unavailable");
		}
	};

	let encrypted_token = match crypto::encrypt_string(token) {
		Ok(enc) => enc,
		Err(error) => {
			tracing::error!(%error, %username, "Failed to encrypt ListenBrainz token");
			return redirect("/portal?error=listenbrainz_link_failed");
		}
	};

	match db
		.link_listenbrainz_account(&username, &encrypted_token, &lb_username)
		.await
	{
		Ok(()) => redirect("/portal?notice=listenbrainz_linked"),
		Err(error) => {
			tracing::error!(%error, %username, "Failed to save ListenBrainz link");
			redirect("/portal?error=listenbrainz_link_failed")
		}
	}
}

async fn unlink_listenbrainz(req: HttpRequest, db: web::Data<DbManager>) -> impl Responder {
	let username = match authenticated_portal_user(&req, &db).await {
		Ok(username) => username,
		Err(response) => return response,
	};

	match db.unlink_listenbrainz_account(&username).await {
		Ok(()) => redirect("/portal?notice=listenbrainz_unlinked"),
		Err(error) => {
			tracing::error!(%error, %username, "Failed to unlink ListenBrainz account");
			redirect("/portal?error=listenbrainz_unlink_failed")
		}
	}
}

async fn toggle_listenbrainz_scrobbling(
	req: HttpRequest,
	form: web::Form<ListenBrainzScrobbleForm>,
	db: web::Data<DbManager>,
) -> impl Responder {
	let username = match authenticated_portal_user(&req, &db).await {
		Ok(username) => username,
		Err(response) => return response,
	};

	let enabled = matches!(form.enabled.as_deref(), Some("true" | "1" | "on"));
	match db
		.set_listenbrainz_scrobble_enabled(&username, enabled)
		.await
	{
		Ok(true) => {
			if enabled {
				redirect("/portal?notice=listenbrainz_scrobbling_enabled")
			} else {
				redirect("/portal?notice=listenbrainz_scrobbling_disabled")
			}
		}
		Ok(false) => redirect("/portal?error=listenbrainz_scrobble_toggle_failed"),
		Err(error) => {
			tracing::error!(%error, %username, "Failed to update ListenBrainz scrobbling setting");
			redirect("/portal?error=listenbrainz_scrobble_toggle_failed")
		}
	}
}

pub fn config(cfg: &mut web::ServiceConfig) {
	cfg.service(
		web::scope("/portal")
			.route("", web::get().to(dashboard))
			.route("/login", web::get().to(login_page))
			.route("/login", web::post().to(login))
			.route("/logout", web::post().to(logout))
			.route("/block", web::post().to(block))
			.route("/unblock", web::post().to(unblock))
			.route("/listenbrainz/link", web::post().to(link_listenbrainz))
			.route("/listenbrainz/unlink", web::post().to(unlink_listenbrainz))
			.route(
				"/listenbrainz/scrobbling",
				web::post().to(toggle_listenbrainz_scrobbling),
			),
	);
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::util::constant_time_eq;

	#[test]
	fn portal_session_cookie_is_host_only_and_respects_secure_flag() {
		let secure_cookie = session_cookie("token".to_string(), true);
		assert_eq!(secure_cookie.name(), SESSION_COOKIE);
		assert_eq!(secure_cookie.path(), Some("/portal"));
		assert_eq!(secure_cookie.secure(), Some(true));
		assert_eq!(secure_cookie.http_only(), Some(true));
		assert_eq!(secure_cookie.same_site(), Some(SameSite::Strict));
		assert!(secure_cookie.domain().is_none());

		let http_cookie = session_cookie("token".to_string(), false);
		assert_eq!(http_cookie.secure(), Some(false));
	}

	#[test]
	fn is_secure_request_detects_https_and_forwarded_proto() {
		let http_req = actix_web::test::TestRequest::get()
			.uri("/portal")
			.to_http_request();
		assert!(!is_secure_request(&http_req));

		let proxied_https_req = actix_web::test::TestRequest::get()
			.uri("/portal")
			.insert_header(("X-Forwarded-Proto", "https"))
			.to_http_request();
		assert!(is_secure_request(&proxied_https_req));
	}

	#[test]
	fn portal_notice_and_error_reject_arbitrary_text() {
		assert_eq!(
			PortalNotice::from_code("blocked").map(PortalNotice::message),
			Some("Content blocked")
		);
		assert_eq!(
			PortalNotice::from_code("unblocked").map(PortalNotice::message),
			Some("Content unblocked")
		);
		assert_eq!(
			PortalNotice::from_code("listenbrainz_linked").map(PortalNotice::message),
			Some("ListenBrainz account linked")
		);
		assert_eq!(
			PortalNotice::from_code("listenbrainz_unlinked").map(PortalNotice::message),
			Some("ListenBrainz account unlinked")
		);
		assert_eq!(
			PortalNotice::from_code("listenbrainz_scrobbling_enabled").map(PortalNotice::message),
			Some("ListenBrainz scrobbling enabled")
		);
		assert_eq!(
			PortalNotice::from_code("listenbrainz_scrobbling_disabled").map(PortalNotice::message),
			Some("ListenBrainz scrobbling disabled")
		);
		assert_eq!(PortalNotice::from_code("Fake phishing banner"), None);

		assert_eq!(
			PortalError::from_code("invalid_kind").map(PortalError::message),
			Some("Invalid content type")
		);
		assert_eq!(
			PortalError::from_code("invalid_listenbrainz_token").map(PortalError::message),
			Some("Invalid ListenBrainz user token")
		);
		assert_eq!(
			PortalError::from_code("listenbrainz_unavailable").map(PortalError::message),
			Some("Could not verify token with ListenBrainz")
		);
		assert_eq!(
			PortalError::from_code("listenbrainz_link_failed").map(PortalError::message),
			Some("Could not save ListenBrainz link")
		);
		assert_eq!(
			PortalError::from_code("listenbrainz_unlink_failed").map(PortalError::message),
			Some("Could not unlink ListenBrainz account")
		);
		assert_eq!(
			PortalError::from_code("listenbrainz_scrobble_toggle_failed").map(PortalError::message),
			Some("Could not update ListenBrainz scrobbling setting")
		);
		assert_eq!(
			PortalError::from_code("rate_limited").map(PortalError::message),
			Some("Too many attempts, please try again shortly")
		);
		assert_eq!(PortalError::from_code("Injected error text"), None);
	}

	#[test]
	fn constant_time_eq_compares_bytes_accurately() {
		assert!(constant_time_eq(b"secret123", b"secret123"));
		assert!(!constant_time_eq(b"secret123", b"secret124"));
		assert!(!constant_time_eq(b"secret", b"secret123"));
		assert!(!constant_time_eq(b"", b"a"));
		assert!(constant_time_eq(b"", b""));
	}
}
