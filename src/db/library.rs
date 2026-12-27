use super::DbManager;
use chrono::{DateTime, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[repr(i16)]
pub(crate) enum ItemKind {
	Song = 0,
	Album = 1,
	Artist = 2,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct ItemState {
	pub kind: ItemKind,
	pub id: i64,
	pub rating: Option<i16>,
	pub average_rating: Option<f64>,
	pub play_count: Option<i64>,
	pub played: Option<DateTime<Utc>>,
	pub bookmark: Option<i64>,
}

pub(crate) struct Play<'a> {
	pub track_id: &'a str,
	pub album_id: i64,
	pub artist_id: i64,
	pub played_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct AlbumHistory {
	pub album_id: Option<i64>,
	pub track_id: Option<String>,
	pub play_count: i64,
	pub played_at: DateTime<Utc>,
}

impl DbManager {
	pub(crate) async fn album_history(
		&self,
		username: &str,
		frequent: bool,
		filtered: bool,
		limit: i64,
	) -> Result<Vec<AlbumHistory>, sqlx::Error> {
		sqlx::query_as(
			"SELECT album_id, CASE WHEN $3 OR album_id IS NULL THEN track_id END AS track_id,
					COUNT(*) AS play_count, MAX(played_at) AS played_at
			 FROM scrobbles WHERE username = $1 AND submission
			 GROUP BY 1, 2
			 ORDER BY CASE WHEN $2 THEN COUNT(*) END DESC, MAX(played_at) DESC, 1, 2
			 LIMIT $4",
		)
		.bind(username)
		.bind(frequent)
		.bind(filtered)
		.bind(limit.max(0))
		.fetch_all(&self.pool)
		.await
	}

	pub(crate) async fn set_rating(
		&self,
		username: &str,
		kind: ItemKind,
		id: i64,
		rating: i16,
	) -> Result<(), sqlx::Error> {
		if rating == 0 {
			sqlx::query("DELETE FROM ratings WHERE username = $1 AND kind = $2 AND entity_id = $3")
				.bind(username)
				.bind(kind)
				.bind(id)
				.execute(&self.pool)
				.await?;
		} else {
			sqlx::query(
				"INSERT INTO ratings (username, kind, entity_id, rating) VALUES ($1, $2, $3, $4)
				 ON CONFLICT (username, kind, entity_id) DO UPDATE
				 SET rating = EXCLUDED.rating WHERE ratings.rating <> EXCLUDED.rating",
			)
			.bind(username)
			.bind(kind)
			.bind(id)
			.bind(rating)
			.execute(&self.pool)
			.await?;
		}
		Ok(())
	}

	pub(crate) async fn highest_rated_albums(
		&self,
		username: &str,
	) -> Result<Vec<i64>, sqlx::Error> {
		sqlx::query_scalar(
			"SELECT entity_id FROM ratings WHERE username = $1 AND kind = $2
			 ORDER BY rating DESC, entity_id",
		)
		.bind(username)
		.bind(ItemKind::Album)
		.fetch_all(&self.pool)
		.await
	}

	pub(crate) async fn item_state(
		&self,
		username: &str,
		songs: &[i64],
		albums: &[i64],
		artists: &[i64],
	) -> Result<Vec<ItemState>, sqlx::Error> {
		sqlx::query_as(
			"WITH requested(kind, id) AS (
				SELECT 0::smallint, unnest($2::bigint[])
				UNION ALL SELECT 1::smallint, unnest($3::bigint[])
				UNION ALL SELECT 2::smallint, unnest($4::bigint[])
			), scores AS (
				SELECT r.kind, r.entity_id AS id,
					MAX(r.rating) FILTER (WHERE r.username = $1) AS rating,
					AVG(r.rating)::float8 AS average_rating
				FROM ratings r JOIN requested q ON (r.kind, r.entity_id) = (q.kind, q.id)
				JOIN subsonic_users u ON u.username = r.username
				WHERE u.tidal_user_id = (SELECT tidal_user_id FROM subsonic_users WHERE username = $1)
				GROUP BY r.kind, r.entity_id
			), plays(kind, id, play_count, played) AS (
				SELECT 0::smallint, track_id::bigint, COUNT(*), MAX(played_at)
				FROM scrobbles WHERE username = $1 AND submission
				AND track_id = ANY(ARRAY(SELECT unnest($2::bigint[])::text)) GROUP BY track_id
				UNION ALL SELECT 1::smallint, album_id, COUNT(*), MAX(played_at)
				FROM scrobbles WHERE username = $1 AND submission
				AND album_id = ANY($3) GROUP BY album_id
				UNION ALL SELECT 2::smallint, artist_id, COUNT(*), MAX(played_at)
				FROM scrobbles WHERE username = $1 AND submission
				AND artist_id = ANY($4) GROUP BY artist_id
			), marks(kind, id, bookmark) AS (
				SELECT 0::smallint, track_id::bigint, position_ms
				FROM bookmarks WHERE username = $1
				AND track_id = ANY(ARRAY(SELECT unnest($2::bigint[])::text))
			)
			SELECT kind, id, rating, average_rating, play_count, played, bookmark
			FROM scores FULL JOIN plays USING (kind, id) FULL JOIN marks USING (kind, id)",
		)
		.bind(username)
		.bind(songs)
		.bind(albums)
		.bind(artists)
		.fetch_all(&self.pool)
		.await
	}

	pub(crate) async fn record_scrobbles_batch(
		&self,
		username: &str,
		entries: &[Play<'_>],
	) -> Result<(), sqlx::Error> {
		match entries {
			[] => return Ok(()),
			[entry] => {
				sqlx::query(
					"INSERT INTO scrobbles (username, track_id, album_id, artist_id, played_at)
					 VALUES ($1, $2, NULLIF($3::bigint, 0), NULLIF($4::bigint, 0), $5)",
				)
				.bind(username)
				.bind(entry.track_id)
				.bind(entry.album_id)
				.bind(entry.artist_id)
				.bind(entry.played_at)
				.execute(&self.pool)
				.await?;
			}
			_ => {
				let mut ids = Vec::with_capacity(entries.len());
				let mut albums = Vec::with_capacity(entries.len());
				let mut artists = Vec::with_capacity(entries.len());
				let mut times = Vec::with_capacity(entries.len());
				for entry in entries {
					ids.push(entry.track_id);
					albums.push(entry.album_id);
					artists.push(entry.artist_id);
					times.push(entry.played_at);
				}
				sqlx::query(
					"INSERT INTO scrobbles (username, track_id, album_id, artist_id, played_at)
					 SELECT $1, id, NULLIF(album, 0), NULLIF(artist, 0), played_at
					 FROM unnest($2::text[], $3::bigint[], $4::bigint[], $5::timestamptz[])
					 AS u(id, album, artist, played_at)",
				)
				.bind(username)
				.bind(ids)
				.bind(albums)
				.bind(artists)
				.bind(times)
				.execute(&self.pool)
				.await?;
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[sqlx::test]
	async fn album_history_groups_songs_before_paging_and_skips_heartbeats(
		pool: sqlx::PgPool,
	) -> Result<(), sqlx::Error> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1')")
			.execute(&db.pool)
			.await?;
		db.create_user("me", "1", None, true, true, false).await?;
		let now = Utc::now();
		let play = |track_id, album_id, mins| Play {
			track_id,
			album_id,
			artist_id: 10,
			played_at: now - chrono::Duration::minutes(mins),
		};
		db.record_scrobbles_batch("me", &[play("1", 9, 3), play("2", 9, 2), play("3", 8, 1)])
			.await?;
		db.record_scrobble("me", "4", now, false).await?;
		let frequent = db.album_history("me", true, false, 1).await?;
		assert_eq!(frequent.len(), 1);
		assert_eq!(frequent[0].album_id, Some(9));
		assert_eq!(frequent[0].play_count, 2);
		assert!(frequent[0].track_id.is_none());
		let recent = db.album_history("me", false, false, 10).await?;
		assert_eq!(recent.len(), 2);
		assert_eq!(recent[0].album_id, Some(8));
		let filtered = db.album_history("me", false, true, 10).await?;
		assert_eq!(filtered.len(), 3);
		assert_eq!(filtered[0].track_id.as_deref(), Some("3"));
		Ok(())
	}

	#[sqlx::test]
	async fn personal_history_and_ratings_respect_resource_and_account_boundaries(
		pool: sqlx::PgPool,
	) -> Result<(), sqlx::Error> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1'), ('2')")
			.execute(&db.pool)
			.await?;
		for (name, owner) in [("me", "1"), ("family", "1"), ("elsewhere", "2")] {
			db.create_user(name, owner, None, true, true, false).await?;
		}
		let song = ItemKind::Song;
		let album = ItemKind::Album;
		let artist = ItemKind::Artist;
		db.set_rating("me", song, 8, 5).await?;
		db.set_rating("me", song, 8, 4).await?;
		db.set_rating("family", song, 8, 2).await?;
		db.set_rating("elsewhere", song, 8, 1).await?;
		db.set_rating("me", album, 8, 3).await?;
		db.set_rating("me", album, 9, 4).await?;
		db.set_rating("me", artist, 8, 5).await?;
		assert_eq!(db.highest_rated_albums("me").await?, [9, 8]);
		db.save_bookmark("me", "8", 777, "test").await?;
		let now = DateTime::from_timestamp(1734711110, 0).expect("timestamp");
		db.record_scrobble("me", "8", now, false).await?;
		db.record_scrobble("me", "8", now, true).await?;
		db.record_scrobble("family", "8", now, true).await?;
		db.record_scrobble("me", "not-a-number", now, true).await?;
		let play = || Play {
			track_id: "8",
			album_id: 8,
			artist_id: 8,
			played_at: now,
		};
		db.record_scrobbles_batch("me", &[play(), play()]).await?;
		db.record_scrobbles_batch("me", &[play()]).await?;
		let states = db.item_state("me", &[8, 100], &[8], &[8]).await?;
		assert_eq!(states.len(), 3);
		let get = |kind| states.iter().find(|s| s.kind == kind).expect("item state");
		assert_eq!(get(song).id, 8);
		assert_eq!(get(song).rating, Some(4));
		assert_eq!(get(song).average_rating, Some(3.0));
		assert_eq!(get(song).play_count, Some(4));
		assert_eq!(get(song).played, Some(now));
		assert_eq!(get(song).bookmark, Some(777));
		assert_eq!(get(album).rating, Some(3));
		assert_eq!(get(album).average_rating, Some(3.0));
		assert_eq!(get(album).play_count, Some(3));
		assert_eq!(get(artist).play_count, Some(3));
		assert_eq!(get(artist).rating, Some(5));
		db.set_rating("me", song, 8, 0).await?;
		let cleared = db.item_state("me", &[8], &[], &[]).await?;
		assert_eq!(cleared[0].rating, None);
		assert_eq!(cleared[0].average_rating, Some(2.0));
		let other = db.item_state("elsewhere", &[8], &[8], &[]).await?;
		assert_eq!(other.len(), 1);
		assert_eq!(other[0].average_rating, Some(1.0));
		assert_eq!(other[0].play_count, None);
		assert_eq!(other[0].bookmark, None);
		Ok(())
	}
}
