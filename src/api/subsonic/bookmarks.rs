use super::interaction::{database_error, visible_track};
use super::mapping::map_tidal_track_ref_with_starred;
use super::middleware::SubsonicContext;
use super::models::{Bookmark, Bookmarks, SubsonicResponseWrapper};
use super::response::SubsonicResponder;
use crate::db::DbManager;
use crate::util::http_client::QsQuery;
use actix_web::web;
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct BookmarkQuery {
	id: Option<String>,
	position: Option<String>,
	comment: Option<String>,
}

pub(super) async fn get_bookmarks(
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let rows = match db.list_bookmarks(&ctx.user).await {
		Ok(rows) => rows,
		Err(error) => return database_error(error),
	};
	let ctx = &*ctx;
	let starred = &ctx.starred_lookup();
	let bookmark = crate::util::fetch_concurrently(rows, 25, |row| async move {
		let track = visible_track(ctx, &row.track_id).await?;
		Some(Bookmark {
			username: row.username,
			position: row.position_ms,
			comment: row.comment,
			created: row.created_at.to_rfc3339(),
			changed: row.updated_at.to_rfc3339(),
			entry: map_tidal_track_ref_with_starred(&track, &starred.read(), None, None),
		})
	})
	.await;
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.bookmarks = Some(Bookmarks { bookmark });
	resp.enrich(ctx).await;
	SubsonicResponder(resp)
}

pub(super) async fn create_bookmark(
	query: QsQuery<BookmarkQuery>,
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let Some(id) = query.id.as_deref().filter(|id| !id.is_empty()) else {
		return SubsonicResponder(SubsonicResponseWrapper::error(10, "Missing id"));
	};
	let Some(position) = query
		.position
		.as_deref()
		.and_then(|p| p.parse::<i64>().ok())
		.filter(|p| *p >= 0)
	else {
		return SubsonicResponder(SubsonicResponseWrapper::error(10, "Invalid position"));
	};
	let Some(track) = visible_track(&ctx, id).await else {
		return SubsonicResponder(SubsonicResponseWrapper::error(70, "Song not found"));
	};
	match db
		.save_bookmark(
			&ctx.user,
			&track.id.to_string(),
			position,
			query.comment.as_deref().unwrap_or_default(),
		)
		.await
	{
		Ok(()) => SubsonicResponder(SubsonicResponseWrapper::ok()),
		Err(error) => database_error(error),
	}
}

pub(super) async fn delete_bookmark(
	query: QsQuery<BookmarkQuery>,
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let Some(id) = query
		.id
		.as_deref()
		.and_then(|id| id.parse::<i64>().ok())
		.filter(|id| *id > 0)
	else {
		return SubsonicResponder(SubsonicResponseWrapper::error(10, "Invalid id"));
	};
	match db.delete_bookmark(&ctx.user, &id.to_string()).await {
		Ok(()) => SubsonicResponder(SubsonicResponseWrapper::ok()),
		Err(error) => database_error(error),
	}
}
