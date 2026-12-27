use super::browsing::get_album_list;
use super::interaction::set_rating;
use super::middleware::{SubsonicContext, SubsonicContextInner};
use super::models::SubsonicResponse;
use super::visibility::VisibilityPolicy;
use crate::config::AppConfig;
use crate::db::{DbManager, library::ItemKind};
use crate::metrics::Metrics;
use crate::tidal::api::TidalApi;
use crate::tidal::manager::{GLOBAL_CONFIG_TEST_LOCK, TidalClientManager};
use crate::tidal::models::entities::{Album, Artist, Track};
use crate::tidal::session::{Session, SessionOptions};
use crate::util::http_client::QsQuery;
use actix_web::{FromRequest, HttpMessage, Responder, body::to_bytes, test, web};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

type Context = web::ReqData<SubsonicContext>;

async fn context(visibility: VisibilityPolicy) -> Context {
	let req = test::TestRequest::default().to_http_request();
	let session = Session::new(SessionOptions::default(), None);
	req.extensions_mut()
		.insert(SubsonicContext::new(SubsonicContextInner {
			db: None,
			user: "rater".to_owned(),
			format: "json",
			tidal_api: TidalApi::new(Arc::new(session), false),
			use_playlists: true,
			use_favorites: true,
			use_event_batch: false,
			visibility,
		}));
	Context::extract(&req).await.expect("request context")
}

async fn setup(pool: sqlx::PgPool) -> Result<web::Data<DbManager>, sqlx::Error> {
	let db = web::Data::new(DbManager { pool });
	sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('967')")
		.execute(&db.pool)
		.await?;
	db.create_user("rater", "967", None, true, true, false)
		.await?;
	let artist = Artist {
		id: 967001,
		name: "Test Artist".into(),
		..Default::default()
	};
	artist.cache();
	let album = Album {
		id: 967001,
		title: "Test Album".into(),
		artist: Some(artist),
		..Default::default()
	};
	album.cache();
	Track {
		id: 967001,
		title: "Test Song".into(),
		album,
		..Default::default()
	}
	.cache_owned();
	Ok(db)
}

async fn rate(db: &web::Data<DbManager>, ctx: &Context, query: &str) -> SubsonicResponse {
	let query = QsQuery(serde_qs::from_str(query).expect("rating query"));
	set_rating(query, ctx.clone(), db.clone()).await.0.response
}

#[sqlx::test]
async fn rating_and_clearing_a_song_preserve_album_and_artist_with_the_same_id(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let db = setup(pool).await?;
	let ctx = context(VisibilityPolicy::default()).await;
	for query in [
		"id=967001&rating=2&mediaType=album",
		"id=967001&rating=3&mediaType=artist",
	] {
		assert_eq!(rate(&db, &ctx, query).await.status, "ok", "{query}");
	}
	for (query, expected) in [
		("id=967001&rating=1", Some(1)),
		("id=967001&rating=5&mediaType=song", Some(5)),
		("id=967001&rating=0", None),
		("id=967001&rating=0&mediaType=track", None),
	] {
		assert_eq!(rate(&db, &ctx, query).await.status, "ok", "{query}");
		let ids = [967001];
		let rows = db.item_state(&ctx.user, &ids, &ids, &ids).await?;
		let rating = |kind| {
			rows.iter()
				.find(|row| row.kind == kind)
				.and_then(|row| row.rating)
		};
		assert_eq!(rating(ItemKind::Song), expected);
		assert_eq!(rating(ItemKind::Album), Some(2));
		assert_eq!(rating(ItemKind::Artist), Some(3));
	}
	Ok(())
}

#[sqlx::test]
async fn malformed_or_hidden_ratings_are_rejected_before_writing(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let db = setup(pool).await?;
	let ctx = context(VisibilityPolicy::default()).await;
	for query in [
		"rating=3",
		"id=0&rating=2",
		"id=967001",
		"id=967001&rating=-1",
		"id=967001&rating=6",
		"id=967001&rating=nan",
		"id=967001&rating=2&mediaType=playlist",
	] {
		let error = rate(&db, &ctx, query)
			.await
			.error
			.expect("malformed request");
		assert_eq!(error.code, 10, "{query}");
	}
	let hidden = context(VisibilityPolicy::new([967001], [], [])).await;
	for query in [
		"id=967001&rating=1",
		"id=967001&rating=2&mediaType=album",
		"id=967001&rating=3&mediaType=artist",
	] {
		let error = rate(&db, &hidden, query)
			.await
			.error
			.expect("hidden artist");
		assert_eq!(error.code, 70, "{query}");
	}
	let ids = [967001];
	assert!(db.item_state(&ctx.user, &ids, &ids, &ids).await?.is_empty());
	Ok(())
}

#[sqlx::test]
async fn empty_history_never_falls_back_to_the_shared_album_cache(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let db = setup(pool).await?;
	let _lock = GLOBAL_CONFIG_TEST_LOCK.lock().await;
	let cancel = CancellationToken::new();
	let (manager, handle) = TidalClientManager::new(
		&AppConfig::from_env(),
		None,
		db.into_inner(),
		cancel.clone(),
		Metrics::new(false).expect("metrics"),
	);
	let manager = web::Data::new(manager);
	let req = test::TestRequest::get()
		.uri("/rest/getAlbumList2.view?f=json")
		.to_http_request();
	let ctx = context(VisibilityPolicy::default()).await;
	for params in ["type=recent", "type=frequent", "type=recent&size=0"] {
		let query = QsQuery(serde_qs::from_str(params).expect("list query"));
		let response = get_album_list(query, req.clone(), manager.clone(), ctx.clone())
			.await
			.respond_to(&req);
		assert_eq!(response.headers().get("X-Total-Count").expect("count"), "0");
		let Ok(bytes) = to_bytes(response.into_body()).await else {
			panic!("expected album list body");
		};
		let json: serde_json::Value = serde_json::from_slice(&bytes).expect("album list JSON");
		assert_eq!(
			json["subsonic-response"]["albumList2"]["album"],
			serde_json::json!([])
		);
	}
	cancel.cancel();
	handle.await.expect("token drain task");
	Ok(())
}

#[sqlx::test]
async fn highest_albums_are_ranked_and_filtered_before_paging(
	pool: sqlx::PgPool,
) -> Result<(), sqlx::Error> {
	let db = setup(pool).await?;
	let ctx = context(VisibilityPolicy::default()).await;
	for id in [967002, 967003] {
		Album {
			id,
			title: format!("Album {id}"),
			..Default::default()
		}
		.cache_owned();
	}
	for query in [
		"id=967001&rating=3&mediaType=album",
		"id=967002&rating=5&mediaType=album",
		"id=967003&rating=4&mediaType=album",
	] {
		assert_eq!(rate(&db, &ctx, query).await.status, "ok");
	}
	assert_eq!(
		db.highest_rated_albums(&ctx.user).await?,
		[967002, 967003, 967001]
	);
	let _lock = GLOBAL_CONFIG_TEST_LOCK.lock().await;
	let cancel = CancellationToken::new();
	let (manager, handle) = TidalClientManager::new(
		&AppConfig::from_env(),
		None,
		db.into_inner(),
		cancel.clone(),
		Metrics::new(false).expect("metrics"),
	);
	let req = test::TestRequest::get()
		.uri("/rest/getAlbumList2.view?f=json")
		.to_http_request();
	let ctx = context(VisibilityPolicy::new([], [967002], [])).await;
	let query = QsQuery(serde_qs::from_str("type=highest&offset=1&size=1").expect("list query"));
	let response = get_album_list(query, req.clone(), web::Data::new(manager), ctx)
		.await
		.respond_to(&req);
	cancel.cancel();
	handle.await.expect("token drain task");
	let Ok(bytes) = to_bytes(response.into_body()).await else {
		panic!("expected album list body");
	};
	let json: serde_json::Value = serde_json::from_slice(&bytes).expect("album list JSON");
	let albums = json["subsonic-response"]["albumList2"]["album"]
		.as_array()
		.expect("album page");
	assert_eq!(albums.len(), 1);
	assert_eq!(albums[0]["id"], "967001");
	Ok(())
}
