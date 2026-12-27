use super::DbManager;
use chrono::{DateTime, Utc};

pub(crate) struct Bookmark {
	pub username: String,
	pub track_id: String,
	pub position_ms: i64,
	pub comment: String,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl DbManager {
	pub(crate) async fn list_bookmarks(
		&self,
		username: &str,
	) -> Result<Vec<Bookmark>, sqlx::Error> {
		sqlx::query_as!(
			Bookmark,
			"SELECT username, track_id, position_ms, comment, created_at, updated_at
			 FROM bookmarks WHERE username = $1 ORDER BY updated_at DESC, track_id",
			username,
		)
		.fetch_all(&self.pool)
		.await
	}

	pub(crate) async fn save_bookmark(
		&self,
		username: &str,
		track_id: &str,
		position_ms: i64,
		comment: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"INSERT INTO bookmarks (username, track_id, position_ms, comment)
			 VALUES ($1, $2, $3, $4)
			 ON CONFLICT (username, track_id) DO UPDATE SET
				position_ms = EXCLUDED.position_ms,
				comment = EXCLUDED.comment,
				updated_at = NOW()",
			username,
			track_id,
			position_ms,
			comment,
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub(crate) async fn delete_bookmark(
		&self,
		username: &str,
		track_id: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"DELETE FROM bookmarks WHERE username = $1 AND track_id = $2",
			username,
			track_id,
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}
}
