use super::bookmarks::{create_bookmark, delete_bookmark, get_bookmarks};
use super::interaction::{
	get_play_queue, get_play_queue_by_index, save_play_queue, save_play_queue_by_index, scrobble,
};
use super::middleware::{SubsonicContext, SubsonicContextInner};
use super::now_playing::{get_now_playing, start};
use super::playlists::{create_playlist, get_playlist, get_playlists};
use super::response::{SubsonicResponder, serialize_subsonic_json_into};
use super::visibility::VisibilityPolicy;
use crate::db::DbManager;
use crate::tidal::api::TidalApi;
use crate::tidal::models::entities::{Album, Track};
use crate::tidal::session::{Session, SessionOptions};
use crate::util::http_client::QsQuery;
use actix_web::{FromRequest, HttpMessage, test, web};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Context = web::ReqData<SubsonicContext>;

async fn context(user: &str, account: i64, blocked: &[i64]) -> Context {
	let mut session = Session::new(SessionOptions::default(), None);
	session.user_id = Some(account);
	let req = test::TestRequest::default().to_http_request();
	req.extensions_mut()
		.insert(SubsonicContext::new(SubsonicContextInner {
			db: None,
			user: user.to_owned(),
			format: "json",
			tidal_api: TidalApi::new(Arc::new(session), false),
			use_playlists: true,
			use_favorites: true,
			use_event_batch: false,
			visibility: VisibilityPolicy::new([], [], blocked.iter().copied()),
		}));
	Context::extract(&req).await.expect("request context")
}

async fn setup(pool: sqlx::PgPool) -> Result<(web::Data<DbManager>, Context), sqlx::Error> {
	let db = web::Data::new(DbManager { pool });
	sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('42')")
		.execute(&db.pool)
		.await?;
	for name in ["alice", "bob"] {
		db.create_user(name, "42", None, true, true, false).await?;
	}
	for id in [940001, 940002] {
		Track {
			id,
			title: format!("Song {id}"),
			album: Album {
				id: id + 10,
				cover: Some(format!("cover-{id}")),
				..Default::default()
			},
			duration: 120,
			..Default::default()
		}
		.cache_owned();
	}
	Ok((db, context("alice", 42, &[]).await))
}

fn params<T: DeserializeOwned>(value: &str) -> QsQuery<T> {
	QsQuery(serde_qs::from_str(value).expect("query parameters"))
}

fn render(response: SubsonicResponder) -> (Value, String) {
	let mut bytes = Vec::new();
	serialize_subsonic_json_into(&response.0, &mut bytes).expect("Subsonic JSON");
	let mut body: Value = serde_json::from_slice(&bytes).expect("valid JSON");
	let xml = quick_xml::se::to_string(&response.0.response).expect("Subsonic XML");
	(body["subsonic-response"].take(), xml)
}

#[sqlx::test]
async fn index_queue_preserves_duplicates_and_remaps_visible_positions(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let (db, ctx) = setup(pool).await?;
	let q = params("id=940001&id=940002&id=940001&currentIndex=2&c=My%20App&position=5000");
	let save = save_play_queue_by_index(q, ctx.clone(), db.clone()).await;
	assert_eq!(save.0.response.status, "ok");
	for invalid in [
		"id=940001",
		"id=940002&currentIndex=1",
		"id=940001&currentIndex=-1",
		"id=940002&currentIndex=abc",
		"id=invalid&currentIndex=0",
		"id=940001&id=0&currentIndex=0",
		"id=-1&currentIndex=0",
		"currentIndex=0",
	] {
		let result = save_play_queue_by_index(params(invalid), ctx.clone(), db.clone()).await;
		assert_eq!(result.0.response.error.expect("invalid index").code, 10);
	}
	let (data, xml) = render(get_play_queue_by_index(ctx.clone(), db.clone()).await);
	let queue = &data["playQueueByIndex"];
	assert_eq!(queue["currentIndex"], 2);
	assert_eq!(queue["entry"][2]["id"], "940001");
	assert_eq!(queue["position"], 5000);
	assert_eq!(queue["changedBy"], "My App");
	assert!(queue.get("current").is_none());
	assert!(xml.contains("<playQueueByIndex currentIndex=\"2\""));
	let (legacy, _) = render(get_play_queue(ctx.clone(), db.clone()).await);
	assert_eq!(legacy["playQueue"]["current"], "940001");
	assert_eq!(legacy["playQueue"]["changedBy"], "My App");
	assert!(legacy["playQueue"].get("currentIndex").is_none());
	let blocked = context("alice", 42, &[940002]).await;
	let (data, _) = render(get_play_queue_by_index(blocked, db.clone()).await);
	assert_eq!(data["playQueueByIndex"]["currentIndex"], 1);
	assert_eq!(data["playQueueByIndex"]["position"], 5000);
	let blocked = context("alice", 42, &[940001]).await;
	let (data, _) = render(get_play_queue_by_index(blocked, db.clone()).await);
	assert!(data["playQueueByIndex"].get("currentIndex").is_none());
	assert!(data["playQueueByIndex"].get("position").is_none());
	let (other, _) =
		render(get_play_queue_by_index(context("bob", 42, &[]).await, db.clone()).await);
	assert_eq!(other["playQueueByIndex"]["entry"], json!([]));
	sqlx::query("UPDATE play_queues SET current_index = NULL WHERE username = 'alice'")
		.execute(&db.pool)
		.await?;
	let (fallback, _) = render(get_play_queue_by_index(ctx.clone(), db.clone()).await);
	assert_eq!(fallback["playQueueByIndex"]["currentIndex"], 0);
	let legacy = params("id=940001&id=940001&current=940001&c=Legacy");
	save_play_queue(legacy, ctx.clone(), db.clone()).await;
	let (data, _) = render(get_play_queue_by_index(ctx.clone(), db.clone()).await);
	assert_eq!(data["playQueueByIndex"]["currentIndex"], 0);
	assert_eq!(data["playQueueByIndex"]["position"], 0);
	save_play_queue_by_index(params("c=Clear"), ctx.clone(), db.clone()).await;
	let (data, _) = render(get_play_queue(ctx, db).await);
	assert_eq!(data["playQueue"]["entry"], json!([]));
	assert!(data["playQueue"].get("current").is_none());
	Ok(())
}

#[sqlx::test]
async fn bookmarks_are_private_visible_and_updatable(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let (db, ctx) = setup(pool).await?;
	let other = context("bob", 42, &[]).await;
	let blocked = context("alice", 42, &[940001]).await;
	let invalid = create_bookmark(params("id=940001&position=-1"), ctx.clone(), db.clone()).await;
	assert_eq!(invalid.0.response.error.expect("invalid position").code, 10);
	let hidden = create_bookmark(params("id=940001&position=0"), blocked.clone(), db.clone()).await;
	assert_eq!(hidden.0.response.error.expect("hidden track").code, 70);
	create_bookmark(params("id=940001&position=0"), ctx.clone(), db.clone()).await;
	let (before, _) = render(get_bookmarks(ctx.clone(), db.clone()).await);
	let updated = params("id=940001&position=1200&comment=One%20%26%20Two");
	create_bookmark(updated, ctx.clone(), db.clone()).await;
	delete_bookmark(params("id=940001"), other.clone(), db.clone()).await;
	for user in [other, blocked] {
		let (data, _) = render(get_bookmarks(user, db.clone()).await);
		assert_eq!(data["bookmarks"]["bookmark"], json!([]));
	}
	let (data, xml) = render(get_bookmarks(ctx.clone(), db.clone()).await);
	let bookmark = &data["bookmarks"]["bookmark"][0];
	assert_eq!(bookmark["username"], "alice");
	assert_eq!(bookmark["position"], 1200);
	assert_eq!(bookmark["comment"], "One & Two");
	assert_eq!(bookmark["entry"]["id"], "940001");
	assert_eq!(
		bookmark["created"],
		before["bookmarks"]["bookmark"][0]["created"]
	);
	assert!(xml.contains("comment=\"One &amp; Two\""));
	assert!(xml.contains("<entry id=\"940001\""));
	delete_bookmark(params("id=940001"), ctx.clone(), db.clone()).await;
	let (after, _) = render(get_bookmarks(ctx, db).await);
	assert_eq!(after["bookmarks"]["bookmark"], json!([]));
	Ok(())
}

#[sqlx::test]
async fn now_playing_expires_and_clears_only_on_matching_submission(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let (db, ctx) = setup(pool).await?;
	let track = ctx
		.tidal_api
		.get_track_arc(940001)
		.await
		.expect("cached track");
	start(
		&ctx,
		&track,
		"Player".into(),
		95,
		Instant::now() - Duration::from_secs(30),
	);
	let (expired, _) = render(get_now_playing(ctx.clone()).await);
	assert_eq!(expired["nowPlaying"]["entry"], json!([]));
	let playing = params("id=940001&submission=false&position=5&c=Player");
	scrobble(playing, ctx.clone(), db.clone()).await;
	for user in [
		context("bob", 42, &[]).await,
		context("alice", 99, &[]).await,
		context("alice", 42, &[940001]).await,
	] {
		let (data, _) = render(get_now_playing(user).await);
		assert_eq!(data["nowPlaying"]["entry"], json!([]));
	}
	scrobble(params("id=940002&c=Player"), ctx.clone(), db.clone()).await;
	scrobble(params("id=940001&c=Other"), ctx.clone(), db.clone()).await;
	let (data, xml) = render(get_now_playing(ctx.clone()).await);
	let entry = &data["nowPlaying"]["entry"][0];
	assert_eq!(entry["username"], "alice");
	assert_eq!(entry["playerName"], "Player");
	assert_eq!(entry["id"], "940001");
	assert_eq!(entry["state"], "playing");
	assert!(entry["positionMs"].as_u64().is_some_and(|ms| ms >= 5000));
	assert!(xml.contains("<nowPlaying><entry username=\"alice\""));
	assert!(xml.contains(" id=\"940001\""));
	scrobble(
		params("id=940002&id=940001&c=Player"),
		ctx.clone(),
		db.clone(),
	)
	.await;
	let (completed, _) = render(get_now_playing(ctx.clone()).await);
	assert_eq!(completed["nowPlaying"]["entry"], json!([]));
	scrobble(
		params("id=940001&submission=false&c=Player"),
		ctx.clone(),
		db,
	)
	.await;
	super::middleware::invalidate_subsonic_user_cache(&ctx.user);
	let (invalidated, _) = render(get_now_playing(ctx).await);
	assert_eq!(invalidated["nowPlaying"]["entry"], json!([]));
	Ok(())
}

#[sqlx::test]
async fn playlist_writes_return_visible_entries_and_matching_cover_art(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let (db, _) = setup(pool).await?;
	let ctx = context("alice", 42, &[940001]).await;
	let (denied, _) = render(get_playlist(params("id=v2_private"), ctx.clone(), db.clone()).await);
	assert_eq!(denied["error"]["code"], 10);
	db.block_entity(
		"alice",
		crate::db::BlockedEntityKind::Track,
		"940001",
		None,
		None,
		None,
	)
	.await?;
	let create = params("name=Test&songId=940001&songId=940002&songId=940002");
	let (initial, xml) = render(create_playlist(create, ctx.clone(), db.clone()).await);
	let playlist = &initial["playlist"];
	let id = playlist["id"].as_str().expect("playlist ID");
	assert_eq!(playlist["songCount"], 2);
	assert_eq!(playlist["duration"], 240);
	assert_eq!(playlist["entry"][0]["id"], "940002");
	assert_eq!(playlist["entry"][1]["id"], "940002");
	assert_eq!(playlist["coverArt"], "cover-940002");
	assert_eq!(playlist["readonly"], false);
	assert_eq!(playlist["public"], false);
	assert!(xml.contains("readonly=\"false\""));
	assert!(!xml.contains("940001"));
	let (list, _) = render(get_playlists(ctx.clone(), db.clone()).await);
	let summary = &list["playlists"]["playlist"][0];
	assert_eq!(summary["coverArt"], playlist["coverArt"]);
	assert_eq!(summary["songCount"], 2);
	assert_eq!(summary["duration"], playlist["duration"]);
	assert!(summary.get("entry").is_none());
	let q = params(&format!("id={id}"));
	let (detail, _) = render(get_playlist(q, ctx.clone(), db.clone()).await);
	assert_eq!(detail["playlist"], *playlist);
	let replacement = params(&format!("playlistId={id}&songId=940002"));
	let (updated, _) = render(create_playlist(replacement, ctx.clone(), db.clone()).await);
	assert_eq!(updated["playlist"]["songCount"], 1);
	assert_eq!(updated["playlist"]["entry"][0]["id"], "940002");
	let rename = params(&format!("playlistId={id}&name=Renamed"));
	let (renamed, _) = render(create_playlist(rename, ctx.clone(), db.clone()).await);
	assert_eq!(renamed["playlist"]["name"], "Renamed");
	assert_eq!(renamed["playlist"]["entry"], updated["playlist"]["entry"]);
	let other = context("bob", 42, &[]).await;
	let q = params(&format!("id={id}"));
	let (private, _) = render(get_playlist(q, other, db.clone()).await);
	assert_eq!(private["error"]["code"], 70);
	let clear = params(&format!("playlistId={id}"));
	let (empty, _) = render(create_playlist(clear, ctx.clone(), db.clone()).await);
	assert_eq!(empty["playlist"]["entry"], json!([]));
	assert!(empty["playlist"].get("coverArt").is_none());
	let (list, _) = render(get_playlists(ctx, db).await);
	let summary = &list["playlists"]["playlist"][0];
	assert_eq!(summary["songCount"], 0);
	assert!(summary.get("coverArt").is_none());
	Ok(())
}

#[sqlx::test]
async fn reported_playback_tracks_clients_and_credits_each_eligible_stop_once(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	use super::report_playback::report_playback;

	let (db, other) = setup(pool).await?;
	db.create_user("timeline", "42", None, true, true, false)
		.await?;
	let ctx = context("timeline", 42, &[]).await;
	let send = |fields: &str| {
		let query = params(&format!("mediaType=song&{fields}"));
		report_playback(query, ctx.clone(), db.clone())
	};
	let count = || {
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM scrobbles WHERE username = 'timeline'")
			.fetch_one(&db.pool)
	};
	let hidden = report_playback(
		params("mediaType=song&mediaId=940001&state=playing&positionMs=0"),
		context("timeline", 42, &[940001]).await,
		db.clone(),
	)
	.await;
	assert_eq!(hidden.0.response.error.expect("blocked song").code, 70);
	send("c=Phone&mediaId=940001&state=starting&positionMs=0").await;
	send("c=Phone&mediaId=940001&state=playing&positionMs=10000&playbackRate=2").await;
	send("c=Phone&mediaId=940001&state=starting&positionMs=0").await;
	send("c=Phone&mediaId=940002&state=stopped&positionMs=70000").await;
	let (data, _) = render(get_now_playing(ctx.clone()).await);
	let phone = &data["nowPlaying"]["entry"][0];
	assert_eq!(phone["state"], "playing");
	assert_eq!(phone["playbackRate"], 2.0);
	assert!(phone["positionMs"].as_u64().is_some_and(|ms| ms >= 10000));
	send("c=Phone&mediaId=940001&state=paused&positionMs=22001").await;
	send("c=Tablet&mediaId=940002&state=playing&positionMs=0&ignoreScrobble=true").await;
	let (data, xml) = render(get_now_playing(ctx.clone()).await);
	let entries = &data["nowPlaying"]["entry"];
	assert_eq!(entries[0]["playerName"], "Tablet");
	assert_ne!(entries[0]["playerId"], entries[1]["playerId"]);
	assert_eq!(entries[1]["state"], "paused");
	assert_eq!(entries[1]["positionMs"], 22001);
	assert_eq!(entries[1]["playerId"], phone["playerId"]);
	assert!(xml.contains("state=\"paused\" positionMs=\"22001\""));
	let (data, _) = render(get_now_playing(other).await);
	assert!(
		!data["nowPlaying"]["entry"]
			.as_array()
			.expect("entries")
			.iter()
			.any(|entry| entry["username"] == "timeline")
	);
	send("c=Tablet&mediaId=940002&state=stopped&positionMs=80000&ignoreScrobble=true").await;
	send("c=Phone&mediaId=940001&state=playing&positionMs=22001").await;
	send("c=Phone&mediaId=940001&state=stopped&positionMs=59999").await;
	assert_eq!(count().await?, 0);
	let (data, _) = render(get_now_playing(ctx.clone()).await);
	assert_eq!(data["nowPlaying"]["entry"], json!([]));
	let stop = "c=Phone&mediaId=940001&state=stopped&positionMs=60000";
	for expected in 1..=2 {
		send("c=Phone&mediaId=940001&state=starting&positionMs=0").await;
		send("c=Phone&mediaId=940001&state=playing&positionMs=500").await;
		let (first, retry) = tokio::join!(send(stop), send(stop));
		assert_eq!(first.0.response.status, "ok");
		assert_eq!(retry.0.response.status, "ok");
		assert_eq!(count().await?, expected);
	}
	send("c=Phone&mediaId=940002&state=stopped&positionMs=70000").await;
	assert_eq!(count().await?, 3);
	super::now_playing::invalidate("timeline");
	Ok(())
}

#[sqlx::test]
async fn failed_stop_can_be_retried_without_crediting_successful_retries(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	use super::report_playback::report_playback;
	let (db, _) = setup(pool).await?;
	let ctx = context("retrying", 42, &[]).await;
	let stop = || {
		report_playback(
			params("c=Phone&mediaType=song&mediaId=940001&state=stopped&positionMs=60000"),
			ctx.clone(),
			db.clone(),
		)
	};
	assert_eq!(
		stop().await.0.response.error.expect("insert failed").code,
		0
	);
	db.create_user("retrying", "42", None, true, true, false)
		.await?;
	assert_eq!(stop().await.0.response.status, "ok");
	assert_eq!(stop().await.0.response.status, "ok");
	let count =
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM scrobbles WHERE username = 'retrying'")
			.fetch_one(&db.pool)
			.await?;
	assert_eq!(count, 1);
	super::now_playing::invalidate("retrying");
	Ok(())
}
