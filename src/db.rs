mod bookmarks;
mod catalog;
pub(crate) mod library;
mod mixes;
mod pages;

use chrono::{DateTime, Utc};
use sqlx::{
	Pool, Postgres,
	postgres::{PgConnectOptions, PgPoolOptions},
};
use std::str::FromStr;
use std::time::Duration;
use uuid::Uuid;

#[allow(dead_code)]
const DEFAULT_DB_MAX_CONNECTIONS: u32 = 10;
#[allow(dead_code)]
const DEFAULT_DB_IDLE_TIMEOUT_SECS: u64 = 120;
const POOL_ACQUIRE_TIMEOUT_SECS: u64 = 10;
const POOL_MAX_LIFETIME_SECS: u64 = 1800;
const STATEMENT_CACHE_CAPACITY: usize = 64;

#[derive(
	Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize, sqlx::Type,
)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "blocked_entity_kind", rename_all = "lowercase")]
pub enum BlockedEntityKind {
	Artist,
	Album,
	Track,
}

impl std::fmt::Display for BlockedEntityKind {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.write_str(match self {
			Self::Artist => "artist",
			Self::Album => "album",
			Self::Track => "track",
		})
	}
}

impl std::str::FromStr for BlockedEntityKind {
	type Err = ();

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		match value {
			"artist" => Ok(Self::Artist),
			"album" => Ok(Self::Album),
			"track" => Ok(Self::Track),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, sqlx::FromRow)]
pub struct BlockedEntity {
	pub username: String,
	pub entity_kind: BlockedEntityKind,
	pub entity_id: String,
	pub display_name: Option<String>,
	pub subtitle: Option<String>,
	pub image_url: Option<String>,
	pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RecentScrobble {
	pub track_id: String,
	pub played_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredTokens {
	pub access_token: Option<String>,
	pub refresh_token: Option<String>,
	pub token_expiry: Option<DateTime<Utc>>,
	pub last_data_request: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LocalPlaylistWithCount {
	pub id: Uuid,
	pub username: String,
	pub name: String,
	pub comment: Option<String>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	pub song_count: i64,
	pub duration: i64,
	pub track_ids: Vec<i64>,
}

pub(crate) enum LocalPlaylistTracks<'a> {
	Keep,
	Replace(&'a [String]),
	Edit {
		remove: &'a [u32],
		add: &'a [String],
	},
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LocalPlaylistError {
	#[error("Playlist not found")]
	NotFound,
	#[error("Invalid song index")]
	InvalidIndex,
	#[error(transparent)]
	Database(#[from] sqlx::Error),
}

#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct PlayQueue {
	pub username: String,
	pub current_track_id: Option<String>,
	pub current_index: Option<i32>,
	pub changed_by: String,
	pub position_ms: Option<i64>,
	pub track_ids: Vec<String>,
	pub updated_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct DbManager {
	pub pool: Pool<Postgres>,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ListenBrainzLink {
	pub listenbrainz_token: String,
	pub listenbrainz_username: String,
	pub scrobble_enabled: bool,
}

#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct UserExportData {
	pub username: String,
	pub tidal_user_id: String,
	pub use_playlists: bool,
	pub use_favorites: bool,
	pub use_event_batch: bool,
	pub listenbrainz_username: Option<String>,
}

impl DbManager {
	#[allow(dead_code)]
	pub async fn new(database_url: &str) -> Result<Self, sqlx::Error> {
		Self::new_with_options(
			database_url,
			DEFAULT_DB_MAX_CONNECTIONS,
			DEFAULT_DB_IDLE_TIMEOUT_SECS,
		)
		.await
	}

	pub async fn new_with_options(
		database_url: &str,
		max_connections: u32,
		idle_timeout_secs: u64,
	) -> Result<Self, sqlx::Error> {
		let connect_options = PgConnectOptions::from_str(database_url)?
			.statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
		let pool = PgPoolOptions::new()
			.max_connections(max_connections.max(1))
			.min_connections(0)
			.acquire_timeout(Duration::from_secs(POOL_ACQUIRE_TIMEOUT_SECS))
			.idle_timeout(Some(Duration::from_secs(idle_timeout_secs.max(1))))
			.max_lifetime(Some(Duration::from_secs(POOL_MAX_LIFETIME_SECS)))
			.connect_with(connect_options)
			.await?;
		Ok(Self { pool })
	}

	pub async fn get_tokens_by_tidal_id(
		&self,
		tidal_id: &str,
	) -> Result<Option<StoredTokens>, sqlx::Error> {
		sqlx::query_as!(
            StoredTokens,
            "SELECT access_token, refresh_token, token_expiry, last_data_request FROM tidal_tokens WHERE tidal_user_id = $1",
            tidal_id
        )
        .fetch_optional(&self.pool)
        .await
	}

	pub async fn save_tokens(
		&self,
		tidal_id: &str,
		tokens: StoredTokens,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
            "INSERT INTO tidal_tokens (tidal_user_id, access_token, refresh_token, token_expiry, last_data_request)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (tidal_user_id) DO UPDATE SET
                 access_token = EXCLUDED.access_token,
                 refresh_token = EXCLUDED.refresh_token,
                 token_expiry = EXCLUDED.token_expiry,
                 last_data_request = COALESCE(EXCLUDED.last_data_request, tidal_tokens.last_data_request)",
            tidal_id,
            tokens.access_token,
            tokens.refresh_token,
            tokens.token_expiry,
            tokens.last_data_request
        )
        .execute(&self.pool)
        .await?;
		Ok(())
	}

	pub async fn delete_tokens(&self, tidal_id: &str) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"DELETE FROM tidal_tokens WHERE tidal_user_id = $1",
			tidal_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn get_tidal_user_for_subsonic(
		&self,
		subsonic_username: &str,
	) -> Result<Option<String>, sqlx::Error> {
		let row = sqlx::query!(
			"SELECT tidal_user_id FROM subsonic_users WHERE username = $1",
			subsonic_username
		)
		.fetch_optional(&self.pool)
		.await?;

		Ok(row.map(|r| r.tidal_user_id))
	}

	pub async fn create_user(
		&self,
		username: &str,
		tidal_user_id: &str,
		encrypted_password: Option<&str>,
		use_playlists: bool,
		use_favorites: bool,
		use_event_batch: bool,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
            "INSERT INTO subsonic_users (username, tidal_user_id, password, use_playlists, use_favorites, use_event_batch) VALUES ($1, $2, $3, $4, $5, $6)",
            username,
            tidal_user_id,
            encrypted_password,
            use_playlists,
            use_favorites,
            use_event_batch
        )
        .execute(&self.pool)
        .await?;
		Ok(())
	}

	#[allow(dead_code)]
	pub async fn delete_user(&self, username: &str) -> Result<(), sqlx::Error> {
		sqlx::query!("DELETE FROM subsonic_users WHERE username = $1", username)
			.execute(&self.pool)
			.await?;
		Ok(())
	}

	pub async fn delete_user_for_owner(
		&self,
		username: &str,
		tidal_user_id: &str,
	) -> Result<bool, sqlx::Error> {
		let result =
			sqlx::query("DELETE FROM subsonic_users WHERE username = $1 AND tidal_user_id = $2")
				.bind(username)
				.bind(tidal_user_id)
				.execute(&self.pool)
				.await?;
		Ok(result.rows_affected() > 0)
	}

	pub async fn list_users_for_tidal_account(
		&self,
		tidal_user_id: &str,
	) -> Result<Vec<String>, sqlx::Error> {
		sqlx::query_scalar!(
			"SELECT username FROM subsonic_users WHERE tidal_user_id = $1",
			tidal_user_id
		)
		.fetch_all(&self.pool)
		.await
	}

	#[allow(dead_code)]
	pub async fn update_user_feature_flags(
		&self,
		username: &str,
		use_playlists: bool,
		use_favorites: bool,
		use_event_batch: bool,
	) -> Result<bool, sqlx::Error> {
		let result = sqlx::query!(
			"UPDATE subsonic_users SET use_playlists = $1, use_favorites = $2, use_event_batch = $3 WHERE username = $4",
			use_playlists,
			use_favorites,
			use_event_batch,
			username
		)
		.execute(&self.pool)
		.await?;
		Ok(result.rows_affected() > 0)
	}

	pub async fn update_user_feature_flags_for_owner(
		&self,
		username: &str,
		tidal_user_id: &str,
		use_playlists: Option<bool>,
		use_favorites: Option<bool>,
		use_event_batch: Option<bool>,
	) -> Result<bool, sqlx::Error> {
		let result = sqlx::query(
			"UPDATE subsonic_users \
			 SET use_playlists = COALESCE($1, use_playlists), \
			     use_favorites = COALESCE($2, use_favorites), \
			     use_event_batch = COALESCE($3, use_event_batch) \
			 WHERE username = $4 AND tidal_user_id = $5",
		)
		.bind(use_playlists)
		.bind(use_favorites)
		.bind(use_event_batch)
		.bind(username)
		.bind(tidal_user_id)
		.execute(&self.pool)
		.await?;
		Ok(result.rows_affected() > 0)
	}

	pub async fn get_user_details(
		&self,
		username: &str,
	) -> Result<Option<(String, String, bool, bool, bool)>, sqlx::Error> {
		let row = sqlx::query!(
			r#"SELECT
                tidal_user_id,
                COALESCE(password, '') as "password!",
                use_playlists as "use_playlists!",
                use_favorites as "use_favorites!",
                use_event_batch as "use_event_batch!"
            FROM subsonic_users WHERE username = $1"#,
			username
		)
		.fetch_optional(&self.pool)
		.await?;

		Ok(row.map(|r| {
			(
				r.tidal_user_id,
				r.password,
				r.use_playlists,
				r.use_favorites,
				r.use_event_batch,
			)
		}))
	}

	pub async fn verify_user_ownership(
		&self,
		subsonic_username: &str,
		tidal_user_id: &str,
	) -> Result<bool, sqlx::Error> {
		sqlx::query_scalar(
			"SELECT EXISTS(SELECT 1 FROM subsonic_users WHERE username = $1 AND tidal_user_id = $2)",
		)
		.bind(subsonic_username)
		.bind(tidal_user_id)
		.fetch_one(&self.pool)
		.await
	}

	pub async fn link_listenbrainz_account(
		&self,
		subsonic_username: &str,
		token: &str,
		listenbrainz_username: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
            "INSERT INTO user_listenbrainz_links (subsonic_username, listenbrainz_token, listenbrainz_username) VALUES ($1, $2, $3) ON CONFLICT (subsonic_username) DO UPDATE SET listenbrainz_token = EXCLUDED.listenbrainz_token, listenbrainz_username = EXCLUDED.listenbrainz_username",
            subsonic_username,
            token,
            listenbrainz_username
        )
        .execute(&self.pool)
        .await?;
		Ok(())
	}

	pub async fn get_listenbrainz_details(
		&self,
		subsonic_username: &str,
	) -> Result<Option<ListenBrainzLink>, sqlx::Error> {
		sqlx::query_as!(
			ListenBrainzLink,
			"SELECT listenbrainz_token, listenbrainz_username, scrobble_enabled FROM user_listenbrainz_links WHERE subsonic_username = $1",
			subsonic_username
		)
		.fetch_optional(&self.pool)
		.await
	}

	pub async fn set_listenbrainz_scrobble_enabled(
		&self,
		subsonic_username: &str,
		enabled: bool,
	) -> Result<bool, sqlx::Error> {
		let result = sqlx::query!(
			"UPDATE user_listenbrainz_links SET scrobble_enabled = $1 WHERE subsonic_username = $2",
			enabled,
			subsonic_username
		)
		.execute(&self.pool)
		.await?;
		Ok(result.rows_affected() > 0)
	}

	pub async fn unlink_listenbrainz_account(
		&self,
		subsonic_username: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"DELETE FROM user_listenbrainz_links WHERE subsonic_username = $1",
			subsonic_username
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn unlink_listenbrainz_account_for_owner(
		&self,
		subsonic_username: &str,
		tidal_user_id: &str,
	) -> Result<bool, sqlx::Error> {
		sqlx::query_scalar(
			"WITH owned AS ( \
				SELECT username FROM subsonic_users WHERE username = $1 AND tidal_user_id = $2 \
			 ), deleted AS ( \
				DELETE FROM user_listenbrainz_links \
				WHERE subsonic_username IN (SELECT username FROM owned) \
			 ) \
			 SELECT EXISTS(SELECT 1 FROM owned)",
		)
		.bind(subsonic_username)
		.bind(tidal_user_id)
		.fetch_one(&self.pool)
		.await
	}

	pub async fn record_scrobble(
		&self,
		username: &str,
		track_id: &str,
		played_at: DateTime<Utc>,
		submission: bool,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"INSERT INTO scrobbles (username, track_id, played_at, submission) VALUES ($1, $2, $3, $4)",
			username,
			track_id,
			played_at,
			submission,
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn list_recent_scrobbles(
		&self,
		username: &str,
		limit: i64,
	) -> Result<Vec<RecentScrobble>, sqlx::Error> {
		sqlx::query_as::<_, RecentScrobble>(
			"SELECT track_id, MAX(played_at) AS played_at FROM scrobbles \
			 WHERE username = $1 GROUP BY track_id ORDER BY played_at DESC LIMIT $2",
		)
		.bind(username)
		.bind(limit.max(0))
		.fetch_all(&self.pool)
		.await
	}

	pub async fn save_web_session(
		&self,
		token_hash: &str,
		tidal_user_id: &str,
		username: &str,
		expires_at: DateTime<Utc>,
	) -> Result<(), sqlx::Error> {
		sqlx::query(
			"INSERT INTO web_sessions (session_id, tidal_user_id, username, expires_at) \
			 VALUES ($1, $2, $3, $4) \
			 ON CONFLICT (session_id) DO UPDATE SET \
			 tidal_user_id = EXCLUDED.tidal_user_id, \
			 username = EXCLUDED.username, \
			 expires_at = EXCLUDED.expires_at",
		)
		.bind(token_hash)
		.bind(tidal_user_id)
		.bind(username)
		.bind(expires_at)
		.execute(&self.pool)
		.await?;

		Ok(())
	}

	pub async fn get_web_session(
		&self,
		token_hash: &str,
	) -> Result<Option<(String, String)>, sqlx::Error> {
		sqlx::query_as::<_, (String, String)>(
			"SELECT tidal_user_id, username FROM web_sessions \
			 WHERE session_id = $1 AND expires_at > NOW()",
		)
		.bind(token_hash)
		.fetch_optional(&self.pool)
		.await
	}

	pub async fn delete_web_session(&self, token_hash: &str) -> Result<(), sqlx::Error> {
		sqlx::query("DELETE FROM web_sessions WHERE session_id = $1")
			.bind(token_hash)
			.execute(&self.pool)
			.await?;
		Ok(())
	}

	pub async fn delete_web_sessions_for_tidal_user(
		&self,
		tidal_user_id: &str,
	) -> Result<u64, sqlx::Error> {
		let result = sqlx::query("DELETE FROM web_sessions WHERE tidal_user_id = $1")
			.bind(tidal_user_id)
			.execute(&self.pool)
			.await?;
		Ok(result.rows_affected())
	}

	pub async fn delete_expired_web_sessions(&self) -> Result<u64, sqlx::Error> {
		let result = sqlx::query("DELETE FROM web_sessions WHERE expires_at <= NOW()")
			.execute(&self.pool)
			.await?;
		Ok(result.rows_affected())
	}

	pub async fn save_play_queue(
		&self,
		username: &str,
		track_ids: &[String],
		current_index: Option<i32>,
		position_ms: Option<i64>,
		changed_by: &str,
	) -> Result<(), sqlx::Error> {
		let current = current_index.and_then(|index| track_ids.get(index as usize));
		sqlx::query!(
			"INSERT INTO play_queues
			 (username, current_track_id, current_index, position_ms, track_ids, changed_by, updated_at)
			 VALUES ($1, $2, $3, $4, $5, $6, NOW())
			 ON CONFLICT (username) DO UPDATE SET
				current_track_id = EXCLUDED.current_track_id,
				current_index = EXCLUDED.current_index,
				position_ms = EXCLUDED.position_ms,
				track_ids = EXCLUDED.track_ids,
				changed_by = EXCLUDED.changed_by,
				updated_at = EXCLUDED.updated_at",
			username,
			current.map(String::as_str),
			current_index,
			position_ms,
			track_ids,
			changed_by,
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn get_all_users_export_data(
		&self,
		tidal_user_id: &str,
	) -> Result<Vec<UserExportData>, sqlx::Error> {
		sqlx::query_as!(
			UserExportData,
			r#"SELECT
                u.username,
                u.tidal_user_id,
                u.use_playlists as "use_playlists!",
                u.use_favorites as "use_favorites!",
                u.use_event_batch as "use_event_batch!",
                l.listenbrainz_username
             FROM subsonic_users u
             LEFT JOIN user_listenbrainz_links l ON u.username = l.subsonic_username
             WHERE u.tidal_user_id = $1"#,
			tidal_user_id
		)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn update_last_data_request(&self, tidal_user_id: &str) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"UPDATE tidal_tokens SET last_data_request = $1 WHERE tidal_user_id = $2",
			Utc::now(),
			tidal_user_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn get_play_queue(&self, username: &str) -> Result<Option<PlayQueue>, sqlx::Error> {
		sqlx::query_as!(
			PlayQueue,
			"SELECT username, current_track_id, current_index, position_ms, track_ids,
			 changed_by, updated_at FROM play_queues WHERE username = $1",
			username
		)
		.fetch_optional(&self.pool)
		.await
	}

	pub async fn get_play_queues_for_tidal_user(
		&self,
		tidal_user_id: &str,
	) -> Result<Vec<PlayQueue>, sqlx::Error> {
		sqlx::query_as!(
			PlayQueue,
			"SELECT q.username, q.current_track_id, q.current_index, q.position_ms,
			 q.track_ids, q.changed_by, q.updated_at
			 FROM play_queues q
			 JOIN subsonic_users u ON q.username = u.username
			 WHERE u.tidal_user_id = $1",
			tidal_user_id
		)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn create_local_playlist(
		&self,
		username: &str,
		name: &str,
		comment: Option<&str>,
		track_ids: &[String],
	) -> Result<LocalPlaylistWithCount, sqlx::Error> {
		let mut tx = self.pool.begin().await?;
		let mut playlist = sqlx::query_as!(
			LocalPlaylistWithCount,
			r#"INSERT INTO local_playlists (username, name, comment)
			 VALUES ($1, $2, $3)
			 RETURNING id, username, name, comment, created_at, updated_at,
				0::bigint AS "song_count!", 0::bigint AS "duration!",
				ARRAY[]::bigint[] AS "track_ids!""#,
			username,
			name,
			comment
		)
		.fetch_one(&mut *tx)
		.await?;
		Self::insert_playlist_tracks(&mut tx, playlist.id, track_ids).await?;
		tx.commit().await?;
		playlist.song_count = track_ids.len() as i64;
		Ok(playlist)
	}

	pub async fn get_local_playlists(
		&self,
		username: &str,
	) -> Result<Vec<LocalPlaylistWithCount>, sqlx::Error> {
		sqlx::query_as!(
			LocalPlaylistWithCount,
			r#"SELECT
				p.id, p.username, p.name, p.comment, p.created_at, p.updated_at,
				COUNT(t.track_id) AS "song_count!", 0::bigint AS "duration!",
				COALESCE(ARRAY_AGG(t.track_id::bigint ORDER BY t.position)
					FILTER (WHERE t.track_id IS NOT NULL), ARRAY[]::bigint[]) AS "track_ids!"
			 FROM local_playlists p
			 LEFT JOIN local_playlist_tracks t ON p.id = t.playlist_id
				AND t.track_id ~ '^[0-9]{1,18}$'
				AND NOT EXISTS (
					SELECT FROM blocked_entities b
					WHERE b.username = p.username AND b.entity_kind = 'track'
						AND b.entity_id = t.track_id
				)
			 WHERE p.username = $1 GROUP BY p.id ORDER BY p.id"#,
			username,
		)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn delete_local_playlist(
		&self,
		id: Uuid,
		username: &str,
	) -> Result<bool, sqlx::Error> {
		let result = sqlx::query("DELETE FROM local_playlists WHERE id = $1 AND username = $2")
			.bind(id)
			.bind(username)
			.execute(&self.pool)
			.await?;
		Ok(result.rows_affected() > 0)
	}

	pub(crate) async fn update_local_playlist(
		&self,
		playlist_id: Uuid,
		username: &str,
		name: Option<&str>,
		comment: Option<&str>,
		tracks: LocalPlaylistTracks<'_>,
	) -> Result<(), LocalPlaylistError> {
		let mut tx = self.pool.begin().await?;
		let updated = sqlx::query(
			"UPDATE local_playlists
			 SET name = COALESCE($1, name), comment = COALESCE($2, comment), updated_at = NOW()
			 WHERE id = $3 AND username = $4",
		)
		.bind(name)
		.bind(comment)
		.bind(playlist_id)
		.bind(username)
		.execute(&mut *tx)
		.await?;
		if updated.rows_affected() == 0 {
			return Err(LocalPlaylistError::NotFound);
		}

		let add = match tracks {
			LocalPlaylistTracks::Keep => &[][..],
			LocalPlaylistTracks::Replace(ids) => {
				sqlx::query("DELETE FROM local_playlist_tracks WHERE playlist_id = $1")
					.bind(playlist_id)
					.execute(&mut *tx)
					.await?;
				ids
			}
			LocalPlaylistTracks::Edit { remove, add } => {
				if !remove.is_empty() {
					Self::remove_playlist_tracks(&mut tx, playlist_id, remove).await?;
				}
				add
			}
		};
		Self::insert_playlist_tracks(&mut tx, playlist_id, add).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn insert_playlist_tracks(
		conn: &mut sqlx::PgConnection,
		playlist_id: Uuid,
		track_ids: &[String],
	) -> Result<(), sqlx::Error> {
		if track_ids.is_empty() {
			return Ok(());
		}
		sqlx::query(
			"INSERT INTO local_playlist_tracks (playlist_id, track_id, position) \
			 SELECT $1, u.track_id, \
			        COALESCE((SELECT MAX(position) + 1 FROM local_playlist_tracks WHERE playlist_id = $1), 0) \
			        + (u.ord - 1)::INT \
			 FROM UNNEST($2::TEXT[]) WITH ORDINALITY AS u(track_id, ord)",
		)
		.bind(playlist_id)
		.bind(track_ids)
		.execute(conn)
		.await?;
		Ok(())
	}

	async fn remove_playlist_tracks(
		conn: &mut sqlx::PgConnection,
		playlist_id: Uuid,
		indices: &[u32],
	) -> Result<(), LocalPlaylistError> {
		let positions = normalize_removal_positions(indices)?;
		let deleted = sqlx::query(
			"DELETE FROM local_playlist_tracks WHERE playlist_id = $1 AND position = ANY($2)",
		)
		.bind(playlist_id)
		.bind(&positions)
		.execute(&mut *conn)
		.await?;
		if deleted.rows_affected() != positions.len() as u64 {
			return Err(LocalPlaylistError::InvalidIndex);
		}
		sqlx::query(
			"UPDATE local_playlist_tracks \
				 SET position = -(position + 1) \
				 WHERE playlist_id = $1 AND position >= 0",
		)
		.bind(playlist_id)
		.execute(&mut *conn)
		.await?;

		sqlx::query(
			"WITH renumbered AS ( \
					SELECT position AS old_pos, \
						(ROW_NUMBER() OVER (ORDER BY position DESC) - 1)::INT AS new_pos \
					FROM local_playlist_tracks \
					WHERE playlist_id = $1 \
				 ) \
				 UPDATE local_playlist_tracks t \
				 SET position = r.new_pos \
				 FROM renumbered r \
				 WHERE t.playlist_id = $1 AND t.position = r.old_pos",
		)
		.bind(playlist_id)
		.execute(&mut *conn)
		.await?;

		Ok(())
	}

	pub async fn get_local_playlist_with_tracks(
		&self,
		playlist_id: Uuid,
		username: &str,
	) -> Result<Option<(LocalPlaylistWithCount, Vec<String>)>, sqlx::Error> {
		#[derive(sqlx::FromRow)]
		struct PlaylistWithTracksRow {
			id: Uuid,
			username: String,
			name: String,
			comment: Option<String>,
			created_at: DateTime<Utc>,
			updated_at: DateTime<Utc>,
			song_count: i64,
			duration: i64,
			track_ids: Vec<String>,
		}

		let row = sqlx::query_as::<_, PlaylistWithTracksRow>(
			"SELECT \
				p.id, p.username, p.name, p.comment, p.created_at, p.updated_at, \
				COUNT(t.track_id) AS song_count, \
				0::bigint AS duration, \
				COALESCE(ARRAY_AGG(t.track_id ORDER BY t.position) FILTER (WHERE t.track_id IS NOT NULL), ARRAY[]::TEXT[]) AS track_ids \
			 FROM local_playlists p \
			 LEFT JOIN local_playlist_tracks t ON p.id = t.playlist_id \
			 WHERE p.id = $1 AND p.username = $2 \
			 GROUP BY p.id",
		)
		.bind(playlist_id)
		.bind(username)
		.fetch_optional(&self.pool)
		.await?;

		Ok(row.map(|r| {
			(
				LocalPlaylistWithCount {
					id: r.id,
					username: r.username,
					name: r.name,
					comment: r.comment,
					created_at: r.created_at,
					updated_at: r.updated_at,
					song_count: r.song_count,
					duration: r.duration,
					track_ids: Vec::new(),
				},
				r.track_ids,
			)
		}))
	}

	#[cfg(test)]
	pub async fn get_local_playlist_tracks(
		&self,
		playlist_id: Uuid,
		username: &str,
	) -> Result<Vec<String>, sqlx::Error> {
		sqlx::query_scalar(
			"SELECT t.track_id \
			 FROM local_playlist_tracks t \
			 JOIN local_playlists p ON p.id = t.playlist_id \
			 WHERE t.playlist_id = $1 AND p.username = $2 \
			 ORDER BY t.position",
		)
		.bind(playlist_id)
		.bind(username)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn star_track_local(
		&self,
		username: &str,
		track_id: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"INSERT INTO local_favorite_tracks (username, track_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
			username,
			track_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn unstar_track_local(
		&self,
		username: &str,
		track_id: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"DELETE FROM local_favorite_tracks WHERE username = $1 AND track_id = $2",
			username,
			track_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn star_album_local(
		&self,
		username: &str,
		album_id: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"INSERT INTO local_favorite_albums (username, album_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
			username,
			album_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn unstar_album_local(
		&self,
		username: &str,
		album_id: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"DELETE FROM local_favorite_albums WHERE username = $1 AND album_id = $2",
			username,
			album_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn star_artist_local(
		&self,
		username: &str,
		artist_id: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"INSERT INTO local_favorite_artists (username, artist_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
			username,
			artist_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn unstar_artist_local(
		&self,
		username: &str,
		artist_id: &str,
	) -> Result<(), sqlx::Error> {
		sqlx::query!(
			"DELETE FROM local_favorite_artists WHERE username = $1 AND artist_id = $2",
			username,
			artist_id
		)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn star_tracks_local_batch(
		&self,
		username: &str,
		track_ids: &[&str],
	) -> Result<(), sqlx::Error> {
		if track_ids.is_empty() {
			return Ok(());
		}
		if track_ids.len() == 1 {
			return self.star_track_local(username, track_ids[0]).await;
		}
		sqlx::query(
			"INSERT INTO local_favorite_tracks (username, track_id) \
			 SELECT $1, UNNEST($2::TEXT[]) ON CONFLICT DO NOTHING",
		)
		.bind(username)
		.bind(track_ids)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn unstar_tracks_local_batch(
		&self,
		username: &str,
		track_ids: &[&str],
	) -> Result<(), sqlx::Error> {
		if track_ids.is_empty() {
			return Ok(());
		}
		if track_ids.len() == 1 {
			return self.unstar_track_local(username, track_ids[0]).await;
		}
		sqlx::query("DELETE FROM local_favorite_tracks WHERE username = $1 AND track_id = ANY($2)")
			.bind(username)
			.bind(track_ids)
			.execute(&self.pool)
			.await?;
		Ok(())
	}

	pub async fn star_albums_local_batch(
		&self,
		username: &str,
		album_ids: &[&str],
	) -> Result<(), sqlx::Error> {
		if album_ids.is_empty() {
			return Ok(());
		}
		if album_ids.len() == 1 {
			return self.star_album_local(username, album_ids[0]).await;
		}
		sqlx::query(
			"INSERT INTO local_favorite_albums (username, album_id) \
			 SELECT $1, UNNEST($2::TEXT[]) ON CONFLICT DO NOTHING",
		)
		.bind(username)
		.bind(album_ids)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn unstar_albums_local_batch(
		&self,
		username: &str,
		album_ids: &[&str],
	) -> Result<(), sqlx::Error> {
		if album_ids.is_empty() {
			return Ok(());
		}
		if album_ids.len() == 1 {
			return self.unstar_album_local(username, album_ids[0]).await;
		}
		sqlx::query("DELETE FROM local_favorite_albums WHERE username = $1 AND album_id = ANY($2)")
			.bind(username)
			.bind(album_ids)
			.execute(&self.pool)
			.await?;
		Ok(())
	}

	pub async fn star_artists_local_batch(
		&self,
		username: &str,
		artist_ids: &[&str],
	) -> Result<(), sqlx::Error> {
		if artist_ids.is_empty() {
			return Ok(());
		}
		if artist_ids.len() == 1 {
			return self.star_artist_local(username, artist_ids[0]).await;
		}
		sqlx::query(
			"INSERT INTO local_favorite_artists (username, artist_id) \
			 SELECT $1, UNNEST($2::TEXT[]) ON CONFLICT DO NOTHING",
		)
		.bind(username)
		.bind(artist_ids)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn unstar_artists_local_batch(
		&self,
		username: &str,
		artist_ids: &[&str],
	) -> Result<(), sqlx::Error> {
		if artist_ids.is_empty() {
			return Ok(());
		}
		if artist_ids.len() == 1 {
			return self.unstar_artist_local(username, artist_ids[0]).await;
		}
		sqlx::query(
			"DELETE FROM local_favorite_artists WHERE username = $1 AND artist_id = ANY($2)",
		)
		.bind(username)
		.bind(artist_ids)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn get_local_favorite_tracks(
		&self,
		username: &str,
	) -> Result<Vec<String>, sqlx::Error> {
		sqlx::query_scalar!(
			"SELECT track_id FROM local_favorite_tracks WHERE username = $1 ORDER BY created_at DESC",
			username
		)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn get_local_favorite_albums(
		&self,
		username: &str,
	) -> Result<Vec<String>, sqlx::Error> {
		sqlx::query_scalar!(
			"SELECT album_id FROM local_favorite_albums WHERE username = $1 ORDER BY created_at DESC",
			username
		)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn get_local_favorite_artists(
		&self,
		username: &str,
	) -> Result<Vec<String>, sqlx::Error> {
		sqlx::query_scalar!(
			"SELECT artist_id FROM local_favorite_artists WHERE username = $1 ORDER BY created_at DESC",
			username
		)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn get_all_local_favorites_map(
		&self,
		username: &str,
	) -> Result<std::collections::HashMap<i64, String>, sqlx::Error> {
		#[derive(sqlx::FromRow)]
		struct FavoriteRow {
			item_id: String,
			created_at: chrono::DateTime<chrono::Utc>,
		}

		let rows = sqlx::query_as::<_, FavoriteRow>(
			r#"
			SELECT track_id AS item_id, created_at FROM local_favorite_tracks WHERE username = $1
			UNION ALL
			SELECT album_id AS item_id, created_at FROM local_favorite_albums WHERE username = $1
			UNION ALL
			SELECT artist_id AS item_id, created_at FROM local_favorite_artists WHERE username = $1
			"#,
		)
		.bind(username)
		.fetch_all(&self.pool)
		.await?;

		let mut favorites = std::collections::HashMap::with_capacity(rows.len());
		for row in rows {
			if let Ok(id) = row.item_id.parse::<i64>() {
				favorites.insert(id, row.created_at.to_rfc3339());
			}
		}

		Ok(favorites)
	}

	pub async fn block_entity(
		&self,
		username: &str,
		entity_kind: BlockedEntityKind,
		entity_id: &str,
		display_name: Option<&str>,
		subtitle: Option<&str>,
		image_url: Option<&str>,
	) -> Result<BlockedEntity, sqlx::Error> {
		sqlx::query_as::<_, BlockedEntity>(
			"INSERT INTO blocked_entities \
			 (username, entity_kind, entity_id, display_name, subtitle, image_url) \
			 VALUES ($1, $2, $3, $4, $5, $6) \
			 ON CONFLICT (username, entity_kind, entity_id) DO UPDATE \
			 SET display_name = COALESCE(EXCLUDED.display_name, blocked_entities.display_name), \
			 subtitle = COALESCE(EXCLUDED.subtitle, blocked_entities.subtitle), \
			 image_url = COALESCE(EXCLUDED.image_url, blocked_entities.image_url) \
			 RETURNING username, entity_kind, entity_id, display_name, subtitle, image_url, \
			 created_at",
		)
		.bind(username)
		.bind(entity_kind)
		.bind(entity_id)
		.bind(display_name)
		.bind(subtitle)
		.bind(image_url)
		.fetch_one(&self.pool)
		.await
	}

	pub async fn unblock_entity(
		&self,
		username: &str,
		entity_kind: BlockedEntityKind,
		entity_id: &str,
	) -> Result<bool, sqlx::Error> {
		let result = sqlx::query(
			"DELETE FROM blocked_entities \
			 WHERE username = $1 AND entity_kind = $2 AND entity_id = $3",
		)
		.bind(username)
		.bind(entity_kind)
		.bind(entity_id)
		.execute(&self.pool)
		.await?;

		Ok(result.rows_affected() > 0)
	}

	pub async fn list_blocked_entities(
		&self,
		username: &str,
	) -> Result<Vec<BlockedEntity>, sqlx::Error> {
		sqlx::query_as::<_, BlockedEntity>(
			"SELECT username, entity_kind, entity_id, display_name, subtitle, image_url, created_at \
			 FROM blocked_entities \
			 WHERE username = $1 \
			 ORDER BY created_at DESC, entity_kind, entity_id",
		)
		.bind(username)
		.fetch_all(&self.pool)
		.await
	}

	pub async fn save_portal_session(
		&self,
		token_hash: &str,
		username: &str,
		expires_at: DateTime<Utc>,
	) -> Result<(), sqlx::Error> {
		sqlx::query(
			"INSERT INTO portal_sessions (token_hash, username, expires_at) VALUES ($1, $2, $3) \
			 ON CONFLICT (token_hash) DO UPDATE SET username = EXCLUDED.username, \
			 expires_at = EXCLUDED.expires_at",
		)
		.bind(token_hash)
		.bind(username)
		.bind(expires_at)
		.execute(&self.pool)
		.await?;
		Ok(())
	}

	pub async fn get_portal_session(
		&self,
		token_hash: &str,
	) -> Result<Option<String>, sqlx::Error> {
		sqlx::query_scalar(
			"SELECT username FROM portal_sessions WHERE token_hash = $1 AND expires_at > NOW()",
		)
		.bind(token_hash)
		.fetch_optional(&self.pool)
		.await
	}

	pub async fn delete_portal_session(&self, token_hash: &str) -> Result<(), sqlx::Error> {
		sqlx::query("DELETE FROM portal_sessions WHERE token_hash = $1")
			.bind(token_hash)
			.execute(&self.pool)
			.await?;
		Ok(())
	}

	pub async fn delete_expired_portal_sessions(&self) -> Result<u64, sqlx::Error> {
		let result = sqlx::query("DELETE FROM portal_sessions WHERE expires_at <= NOW()")
			.execute(&self.pool)
			.await?;
		Ok(result.rows_affected())
	}
}

fn normalize_removal_positions(indices: &[u32]) -> Result<Vec<i32>, LocalPlaylistError> {
	let mut positions = indices
		.iter()
		.copied()
		.map(i32::try_from)
		.collect::<Result<Vec<_>, _>>()
		.map_err(|_| LocalPlaylistError::InvalidIndex)?;
	positions.sort_unstable();
	positions.dedup();
	Ok(positions)
}

#[cfg(test)]
mod tests {
	use super::*;

	async fn setup_test_user(db: &DbManager) -> (String, String) {
		let tidal_id = format!("tidal_{}", uuid::Uuid::new_v4());
		let username = format!("user_{}", uuid::Uuid::new_v4());
		let tokens = StoredTokens {
			access_token: Some("access".into()),
			refresh_token: None,
			token_expiry: None,
			last_data_request: None,
		};
		db.save_tokens(&tidal_id, tokens).await.unwrap();
		db.create_user(&username, &tidal_id, Some("pass"), true, true, false)
			.await
			.unwrap();
		(username, tidal_id)
	}

	#[sqlx::test]
	async fn test_db_user_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let (test_user, tidal_id) = setup_test_user(&db).await;

		let details = db
			.get_user_details(&test_user)
			.await
			.expect("Fetch details");
		assert!(details.is_some());
		let (t_id, enc_p, up, uf, _) = details.unwrap();
		assert_eq!(t_id, tidal_id);
		assert_eq!(enc_p, "pass");
		assert!(up);
		assert!(uf);

		db.update_user_feature_flags(&test_user, false, false, true)
			.await
			.expect("Update flags");

		let details2 = db
			.get_user_details(&test_user)
			.await
			.expect("Fetch updated");
		assert!(!details2.unwrap().2); // use_playlists is false

		db.delete_user(&test_user).await.expect("Delete user");
		let details_after_delete = db
			.get_user_details(&test_user)
			.await
			.expect("Fetch deleted");
		assert!(details_after_delete.is_none());
	}

	#[sqlx::test]
	async fn test_db_tokens_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let tidal_id = format!("tidal_user_{}", uuid::Uuid::new_v4());
		let tokens = StoredTokens {
			access_token: Some("access_123".into()),
			refresh_token: Some("refresh_123".into()),
			token_expiry: Some(chrono::Utc::now()),
			last_data_request: Some(chrono::Utc::now()),
		};

		db.save_tokens(&tidal_id, tokens.clone())
			.await
			.expect("Save tokens");

		let fetched = db
			.get_tokens_by_tidal_id(&tidal_id)
			.await
			.expect("Fetch tokens");
		assert!(fetched.is_some());
		let f = fetched.unwrap();
		assert_eq!(f.access_token.as_deref(), Some("access_123"));
		assert_eq!(f.refresh_token.as_deref(), Some("refresh_123"));

		db.delete_tokens(&tidal_id).await.expect("Delete tokens");
		let fetched_deleted = db
			.get_tokens_by_tidal_id(&tidal_id)
			.await
			.expect("Fetch deleted");
		assert!(fetched_deleted.is_none());
	}

	#[test]
	fn test_normalize_removal_positions() {
		assert_eq!(
			normalize_removal_positions(&[1, 3, 1, 0, 3]).expect("positions"),
			[0, 1, 3]
		);
		assert!(matches!(
			normalize_removal_positions(&[0, u32::MAX]),
			Err(LocalPlaylistError::InvalidIndex)
		));
		assert!(
			normalize_removal_positions(&[])
				.expect("empty list")
				.is_empty()
		);
	}

	#[sqlx::test]
	async fn test_db_web_session_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };
		let (username, tidal_user) = setup_test_user(&db).await;

		let active_hash = format!("ws_active_{}", uuid::Uuid::new_v4());
		let expired_hash = format!("ws_expired_{}", uuid::Uuid::new_v4());
		let second_hash = format!("ws_second_{}", uuid::Uuid::new_v4());

		db.save_web_session(
			&active_hash,
			&tidal_user,
			&username,
			Utc::now() + chrono::Duration::days(30),
		)
		.await
		.expect("Save active web session");

		let session = db
			.get_web_session(&active_hash)
			.await
			.expect("Get active web session");
		assert_eq!(session, Some((tidal_user.clone(), username.clone())));

		db.save_web_session(
			&expired_hash,
			&tidal_user,
			&username,
			Utc::now() - chrono::Duration::hours(1),
		)
		.await
		.expect("Save expired web session");
		assert!(
			db.get_web_session(&expired_hash)
				.await
				.expect("Expired session ignored")
				.is_none()
		);
		assert_eq!(
			db.delete_expired_web_sessions()
				.await
				.expect("Delete expired web sessions"),
			1
		);

		db.save_web_session(
			&second_hash,
			&tidal_user,
			&username,
			Utc::now() + chrono::Duration::days(30),
		)
		.await
		.expect("Save second web session");

		db.delete_web_session(&active_hash)
			.await
			.expect("Delete single web session");
		assert!(
			db.get_web_session(&active_hash)
				.await
				.expect("Get deleted")
				.is_none()
		);
		assert!(
			db.get_web_session(&second_hash)
				.await
				.expect("Second session still present")
				.is_some()
		);

		assert_eq!(
			db.delete_web_sessions_for_tidal_user(&tidal_user)
				.await
				.expect("Delete all sessions for tidal user"),
			1
		);
		assert!(
			db.get_web_session(&second_hash)
				.await
				.expect("Second session removed")
				.is_none()
		);
	}

	#[sqlx::test]
	async fn test_db_local_playlists_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let (username, _) = setup_test_user(&db).await;
		let (other_user, _) = setup_test_user(&db).await;
		let created_pl = db
			.create_local_playlist(&username, "My Test Playlist", Some("Cool songs"), &[])
			.await
			.expect("Create playlist");

		let playlists = db
			.get_local_playlists(&username)
			.await
			.expect("Get playlists");
		assert_eq!(playlists.len(), 1);
		assert_eq!(playlists[0].name, "My Test Playlist");

		assert!(
			db.get_local_playlist_with_tracks(created_pl.id, &other_user)
				.await
				.expect("Get playlist as other user")
				.is_none()
		);
		let extra = ["999".into()];
		for tracks in [
			LocalPlaylistTracks::Keep,
			LocalPlaylistTracks::Replace(&extra),
			LocalPlaylistTracks::Edit {
				remove: &[],
				add: &extra,
			},
		] {
			assert!(matches!(
				db.update_local_playlist(
					created_pl.id,
					&other_user,
					Some("Hijacked"),
					None,
					tracks
				)
				.await,
				Err(LocalPlaylistError::NotFound)
			));
		}
		assert!(
			!db.delete_local_playlist(created_pl.id, &other_user)
				.await
				.expect("Delete playlist as other user")
		);

		let track_ids = vec![
			"100".to_string(),
			"200".to_string(),
			"300".to_string(),
			"400".to_string(),
		];
		db.update_local_playlist(
			created_pl.id,
			&username,
			None,
			None,
			LocalPlaylistTracks::Edit {
				remove: &[],
				add: &track_ids,
			},
		)
		.await
		.expect("Add tracks");

		assert!(
			db.get_local_playlist_tracks(created_pl.id, &other_user)
				.await
				.expect("Get tracks as other user")
				.is_empty()
		);

		assert!(matches!(
			db.update_local_playlist(
				created_pl.id,
				&other_user,
				None,
				None,
				LocalPlaylistTracks::Edit {
					remove: &[0, 2],
					add: &[]
				}
			)
			.await,
			Err(LocalPlaylistError::NotFound)
		));
		db.update_local_playlist(
			created_pl.id,
			&username,
			None,
			None,
			LocalPlaylistTracks::Edit {
				remove: &[1, 3, 1],
				add: &[],
			},
		)
		.await
		.expect("Remove multiple tracks");

		let tracks = db
			.get_local_playlist_tracks(created_pl.id, &username)
			.await
			.expect("Get remaining tracks");
		assert_eq!(tracks, vec!["100", "300"]);

		db.update_local_playlist(
			created_pl.id,
			&username,
			None,
			None,
			LocalPlaylistTracks::Replace(&["500".into()]),
		)
		.await
		.expect("Replace tracks");
		assert_eq!(
			db.get_local_playlist_tracks(created_pl.id, &username)
				.await
				.expect("Get replaced tracks"),
			vec!["500"]
		);

		assert!(
			db.delete_local_playlist(created_pl.id, &username)
				.await
				.expect("Delete playlist")
		);
		let playlists_after = db
			.get_local_playlists(&username)
			.await
			.expect("Get playlists");
		assert!(playlists_after.is_empty());
	}

	#[sqlx::test]
	async fn local_playlist_writes_roll_back_on_missing_positions_and_insert_failures(
		pool: sqlx::PgPool,
	) -> Result<(), LocalPlaylistError> {
		let db = DbManager { pool };
		let (user, _) = setup_test_user(&db).await;
		sqlx::query("ALTER TABLE local_playlist_tracks ADD CHECK (track_id <> '999')")
			.execute(&db.pool)
			.await?;
		let rejected = ["33".into(), "999".into()];
		assert!(
			db.create_local_playlist(&user, "Rejected", None, &rejected)
				.await
				.is_err()
		);
		assert!(db.get_local_playlists(&user).await?.is_empty());

		let original = ["11".into(), "22".into(), "11".into()];
		let created = db
			.create_local_playlist(&user, "Original", Some("A"), &original)
			.await?;
		for (tracks, invalid_index) in [
			(
				LocalPlaylistTracks::Edit {
					remove: &[0, 99],
					add: &[],
				},
				true,
			),
			(LocalPlaylistTracks::Replace(&rejected), false),
			(
				LocalPlaylistTracks::Edit {
					remove: &[1],
					add: &rejected,
				},
				false,
			),
		] {
			let result = db
				.update_local_playlist(created.id, &user, Some("Renamed"), Some("B"), tracks)
				.await;
			if invalid_index {
				assert!(matches!(result, Err(LocalPlaylistError::InvalidIndex)));
			} else {
				assert!(matches!(result, Err(LocalPlaylistError::Database(_))));
			}
			let (stored, ids) = db
				.get_local_playlist_with_tracks(created.id, &user)
				.await?
				.expect("original playlist");
			assert_eq!(stored.name, created.name);
			assert_eq!(stored.comment, created.comment);
			assert_eq!(stored.updated_at, created.updated_at);
			assert_eq!(ids, original);
		}
		Ok(())
	}

	#[sqlx::test]
	async fn local_playlist_edits_preserve_duplicate_tracks_and_compact_positions(
		pool: sqlx::PgPool,
	) -> Result<(), LocalPlaylistError> {
		let db = DbManager { pool };
		let (user, _) = setup_test_user(&db).await;
		let original = ["11".into(), "22".into(), "11".into()];
		let created = db
			.create_local_playlist(&user, "Original", Some("A"), &original)
			.await?;
		let id = created.id;
		db.update_local_playlist(id, &user, Some("Renamed"), None, LocalPlaylistTracks::Keep)
			.await?;
		assert_eq!(db.get_local_playlist_tracks(id, &user).await?, original);
		let tracks = LocalPlaylistTracks::Edit {
			remove: &[1, 1],
			add: &["33".into(), "33".into()],
		};
		db.update_local_playlist(id, &user, None, Some("B"), tracks)
			.await?;
		let (stored, ids) = db
			.get_local_playlist_with_tracks(id, &user)
			.await?
			.expect("updated playlist");
		assert_eq!(stored.name, "Renamed");
		assert_eq!(stored.comment.as_deref(), Some("B"));
		assert_eq!(ids, ["11", "11", "33", "33"]);
		let positions: Vec<i32> = sqlx::query_scalar(
			"SELECT position FROM local_playlist_tracks WHERE playlist_id = $1 ORDER BY position",
		)
		.bind(id)
		.fetch_all(&db.pool)
		.await?;
		assert_eq!(positions, [0, 1, 2, 3]);
		db.update_local_playlist(id, &user, None, None, LocalPlaylistTracks::Replace(&[]))
			.await?;
		assert!(db.get_local_playlist_tracks(id, &user).await?.is_empty());
		Ok(())
	}

	#[sqlx::test]
	async fn test_db_local_favorites_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let (username, _) = setup_test_user(&db).await;
		db.star_track_local(&username, "1056708")
			.await
			.expect("Star track");

		let map = db
			.get_all_local_favorites_map(&username)
			.await
			.expect("Get favorites map");
		assert!(map.contains_key(&1056708));

		db.unstar_track_local(&username, "1056708")
			.await
			.expect("Unstar track");

		let map_after = db
			.get_all_local_favorites_map(&username)
			.await
			.expect("Get favorites map");
		assert!(!map_after.contains_key(&1056708));
	}

	#[sqlx::test]
	async fn test_db_play_queue_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let (username, _) = setup_test_user(&db).await;
		let ids = vec!["1056708".into(), "140516546".into(), "1056708".into()];
		db.save_play_queue(&username, &ids, Some(2), Some(12000), "Player")
			.await
			.expect("Save play queue");

		let q = db
			.get_play_queue(&username)
			.await
			.expect("Get play queue")
			.expect("saved queue");
		assert_eq!(q.current_track_id.as_deref(), Some("1056708"));
		assert_eq!(q.current_index, Some(2));
		assert_eq!(q.changed_by, "Player");
		assert_eq!(q.track_ids, ids);
	}

	#[sqlx::test]
	async fn test_db_listenbrainz_link_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let (username, _) = setup_test_user(&db).await;
		db.link_listenbrainz_account(&username, "token_abc", "lb_user_1")
			.await
			.expect("Link listenbrainz");

		let details = db
			.get_listenbrainz_details(&username)
			.await
			.expect("Get listenbrainz details");
		assert!(details.is_some());
		let link = details.unwrap();
		assert_eq!(link.listenbrainz_token, "token_abc");
		assert_eq!(link.listenbrainz_username, "lb_user_1");
		assert!(link.scrobble_enabled);

		assert!(
			db.set_listenbrainz_scrobble_enabled(&username, false)
				.await
				.expect("Disable listenbrainz scrobbling")
		);
		let disabled = db
			.get_listenbrainz_details(&username)
			.await
			.expect("Get disabled details")
			.expect("Details exist");
		assert!(!disabled.scrobble_enabled);

		assert!(
			db.set_listenbrainz_scrobble_enabled(&username, true)
				.await
				.expect("Re-enable listenbrainz scrobbling")
		);
		let reenabled = db
			.get_listenbrainz_details(&username)
			.await
			.expect("Get reenabled details")
			.expect("Details exist");
		assert!(reenabled.scrobble_enabled);

		db.link_listenbrainz_account(&username, "token_xyz", "lb_user_2")
			.await
			.expect("Update listenbrainz link");
		let updated = db
			.get_listenbrainz_details(&username)
			.await
			.expect("Get updated listenbrainz details")
			.expect("Updated details exist");
		assert_eq!(updated.listenbrainz_token, "token_xyz");
		assert_eq!(updated.listenbrainz_username, "lb_user_2");

		db.unlink_listenbrainz_account(&username)
			.await
			.expect("Unlink listenbrainz");
		assert!(
			!db.set_listenbrainz_scrobble_enabled(&username, false)
				.await
				.expect("Toggle after unlink")
		);
		let unlinked = db
			.get_listenbrainz_details(&username)
			.await
			.expect("Get unlinked");
		assert!(unlinked.is_none());
	}

	#[sqlx::test]
	async fn test_db_local_album_and_artist_favorites(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let (username, _) = setup_test_user(&db).await;

		db.star_album_local(&username, "202020")
			.await
			.expect("Star album");
		db.star_artist_local(&username, "303030")
			.await
			.expect("Star artist");

		let fav_albums = db
			.get_local_favorite_albums(&username)
			.await
			.expect("Get favorite albums");
		assert_eq!(fav_albums, vec!["202020"]);

		let fav_artists = db
			.get_local_favorite_artists(&username)
			.await
			.expect("Get favorite artists");
		assert_eq!(fav_artists, vec!["303030"]);

		db.unstar_album_local(&username, "202020")
			.await
			.expect("Unstar album");
		db.unstar_artist_local(&username, "303030")
			.await
			.expect("Unstar artist");

		assert!(
			db.get_local_favorite_albums(&username)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			db.get_local_favorite_artists(&username)
				.await
				.unwrap()
				.is_empty()
		);
	}

	#[sqlx::test]
	async fn test_db_blocked_entities_crud(pool: sqlx::PgPool) {
		let db = DbManager { pool };
		let (username, _) = setup_test_user(&db).await;

		let blocked = db
			.block_entity(
				&username,
				BlockedEntityKind::Artist,
				"303030",
				Some("Test Artist"),
				None,
				None,
			)
			.await
			.expect("Block artist");
		assert_eq!(blocked.entity_kind, BlockedEntityKind::Artist);
		assert_eq!(blocked.entity_id, "303030");

		let duplicate = db
			.block_entity(
				&username,
				BlockedEntityKind::Artist,
				"303030",
				None,
				Some("Artist"),
				None,
			)
			.await
			.expect("Block artist idempotently");
		assert_eq!(duplicate.created_at, blocked.created_at);

		db.block_entity(
			&username,
			BlockedEntityKind::Track,
			"1056708",
			Some("Test Track"),
			Some("Test Artist"),
			None,
		)
		.await
		.expect("Block track");
		let artists: Vec<_> = db
			.list_blocked_entities(&username)
			.await
			.expect("List blocked entities")
			.into_iter()
			.filter(|entity| entity.entity_kind == BlockedEntityKind::Artist)
			.collect();
		assert_eq!(artists.len(), 1);
		assert_eq!(artists[0].display_name.as_deref(), Some("Test Artist"));
		assert_eq!(artists[0].subtitle.as_deref(), Some("Artist"));
		assert_eq!(
			db.list_blocked_entities(&username)
				.await
				.expect("List all blocked entities")
				.len(),
			2
		);

		assert!(
			db.unblock_entity(&username, BlockedEntityKind::Track, "1056708")
				.await
				.expect("Unblock track")
		);
		assert!(
			!db.unblock_entity(&username, BlockedEntityKind::Track, "1056708")
				.await
				.expect("Unblock absent track")
		);
	}

	#[sqlx::test]
	async fn test_db_recent_scrobbles_are_deduplicated_and_ordered(pool: sqlx::PgPool) {
		let db = DbManager { pool };
		let (username, _) = setup_test_user(&db).await;
		let now = DateTime::<Utc>::from_timestamp_micros(Utc::now().timestamp_micros())
			.expect("Current timestamp");
		db.record_scrobble(
			&username,
			"track-1",
			now - chrono::Duration::minutes(3),
			false,
		)
		.await
		.expect("Record first play");
		db.record_scrobble(
			&username,
			"track-2",
			now - chrono::Duration::minutes(2),
			true,
		)
		.await
		.expect("Record second track");
		db.record_scrobble(
			&username,
			"track-1",
			now - chrono::Duration::minutes(1),
			true,
		)
		.await
		.expect("Record latest play");

		let recent = db
			.list_recent_scrobbles(&username, 12)
			.await
			.expect("List recent scrobbles");
		assert_eq!(recent.len(), 2);
		assert_eq!(recent[0].track_id, "track-1");
		assert_eq!(recent[0].played_at, now - chrono::Duration::minutes(1));
		assert_eq!(recent[1].track_id, "track-2");
	}

	#[sqlx::test]
	async fn test_db_frequent_scrobbles_ordering(pool: sqlx::PgPool) {
		let db = DbManager { pool };
		let (username, _) = setup_test_user(&db).await;
		let now = DateTime::<Utc>::from_timestamp_micros(Utc::now().timestamp_micros())
			.expect("Current timestamp");

		for mins_ago in [10, 9, 8] {
			db.record_scrobble(
				&username,
				"most-played",
				now - chrono::Duration::minutes(mins_ago),
				true,
			)
			.await
			.expect("Record frequent track");
		}
		db.record_scrobble(
			&username,
			"tie-newer",
			now - chrono::Duration::minutes(1),
			true,
		)
		.await
		.expect("Record tie-newer");
		db.record_scrobble(
			&username,
			"tie-older",
			now - chrono::Duration::minutes(5),
			true,
		)
		.await
		.expect("Record tie-older");
		db.record_scrobble(&username, "now-playing-only", now, false)
			.await
			.expect("Record now-playing only");

		let frequent = db
			.album_history(&username, true, false, 10)
			.await
			.expect("List frequent scrobbles");
		let ids: Vec<&str> = frequent
			.iter()
			.filter_map(|s| s.track_id.as_deref())
			.collect();
		assert_eq!(ids, vec!["most-played", "tie-newer", "tie-older"]);
	}

	#[sqlx::test]
	async fn test_db_portal_session_expiry_and_deletion(pool: sqlx::PgPool) {
		let db = DbManager { pool };
		let (username, _) = setup_test_user(&db).await;

		db.save_portal_session(
			"active_hash",
			&username,
			Utc::now() + chrono::Duration::hours(1),
		)
		.await
		.expect("Save active portal session");
		assert_eq!(
			db.get_portal_session("active_hash")
				.await
				.expect("Get active portal session")
				.as_deref(),
			Some(username.as_str())
		);

		db.save_portal_session(
			"expired_hash",
			&username,
			Utc::now() - chrono::Duration::hours(1),
		)
		.await
		.expect("Save expired portal session");
		assert!(
			db.get_portal_session("expired_hash")
				.await
				.expect("Get expired portal session")
				.is_none()
		);
		assert_eq!(
			db.delete_expired_portal_sessions()
				.await
				.expect("Delete expired portal sessions"),
			1
		);

		db.delete_portal_session("active_hash")
			.await
			.expect("Delete active portal session");
		assert!(
			db.get_portal_session("active_hash")
				.await
				.expect("Get deleted portal session")
				.is_none()
		);
	}

	#[sqlx::test]
	async fn test_db_concurrent_playlist_track_insertion(pool: sqlx::PgPool) {
		let db = DbManager { pool };

		let (username, _) = setup_test_user(&db).await;
		let playlist = db
			.create_local_playlist(&username, "Concurrent Playlist", None, &[])
			.await
			.expect("Create playlist");

		let db_arc = std::sync::Arc::new(db);
		let playlist_id = playlist.id;

		let mut handles = Vec::new();
		for i in 0..5 {
			let db_clone = db_arc.clone();
			let user_clone = username.clone();
			handles.push(tokio::spawn(async move {
				let track_id = format!("{}", 90000 + i);
				db_clone
					.update_local_playlist(
						playlist_id,
						&user_clone,
						None,
						None,
						LocalPlaylistTracks::Edit {
							remove: &[],
							add: &[track_id],
						},
					)
					.await
					.expect("Add track concurrently");
			}));
		}

		for handle in handles {
			handle.await.expect("Join task");
		}

		let tracks = db_arc
			.get_local_playlist_tracks(playlist_id, &username)
			.await
			.expect("Get tracks");
		assert_eq!(tracks.len(), 5);
	}

	#[sqlx::test]
	async fn test_db_owner_scoped_user_mutations_and_lb_unlink(pool: sqlx::PgPool) {
		let db = DbManager { pool };
		let (alice, alice_tidal) = setup_test_user(&db).await;
		let (_bob, bob_tidal) = setup_test_user(&db).await;

		assert!(
			db.verify_user_ownership(&alice, &alice_tidal)
				.await
				.expect("verify own")
		);
		assert!(
			!db.verify_user_ownership(&alice, &bob_tidal)
				.await
				.expect("verify non-own")
		);

		assert!(
			!db.update_user_feature_flags_for_owner(&alice, &bob_tidal, Some(false), None, None)
				.await
				.expect("update non-own")
		);
		assert!(
			db.update_user_feature_flags_for_owner(
				&alice,
				&alice_tidal,
				Some(false),
				None,
				Some(true)
			)
			.await
			.expect("update own partial")
		);
		let (_, _, use_pl, use_fav, use_eb) = db
			.get_user_details(&alice)
			.await
			.expect("fetch details")
			.expect("user exists");
		assert!(!use_pl);
		assert!(use_fav);
		assert!(use_eb);

		db.link_listenbrainz_account(&alice, "tok", "lb_alice")
			.await
			.expect("link lb");
		assert!(
			!db.unlink_listenbrainz_account_for_owner(&alice, &bob_tidal)
				.await
				.expect("unlink non-own")
		);
		assert!(
			db.get_listenbrainz_details(&alice)
				.await
				.expect("still linked")
				.is_some()
		);
		assert!(
			db.unlink_listenbrainz_account_for_owner(&alice, &alice_tidal)
				.await
				.expect("unlink own")
		);
		assert!(
			db.get_listenbrainz_details(&alice)
				.await
				.expect("unlinked")
				.is_none()
		);
		assert!(
			db.unlink_listenbrainz_account_for_owner(&alice, &alice_tidal)
				.await
				.expect("unlink own idempotent")
		);

		assert!(
			!db.delete_user_for_owner(&alice, &bob_tidal)
				.await
				.expect("delete non-own")
		);
		assert!(
			db.delete_user_for_owner(&alice, &alice_tidal)
				.await
				.expect("delete own")
		);
		assert!(
			db.get_user_details(&alice)
				.await
				.expect("deleted")
				.is_none()
		);
	}

	#[sqlx::test]
	async fn test_db_batch_favorites_scrobbles_and_playlist_with_tracks(pool: sqlx::PgPool) {
		let db = DbManager { pool };
		let (username, _) = setup_test_user(&db).await;
		let (other_user, _) = setup_test_user(&db).await;

		db.star_tracks_local_batch(&username, &["101", "102", "101"])
			.await
			.expect("batch star tracks");
		db.star_albums_local_batch(&username, &["201", "202"])
			.await
			.expect("batch star albums");
		db.star_artists_local_batch(&username, &["301"])
			.await
			.expect("batch star artists");

		assert_eq!(
			db.get_local_favorite_tracks(&username).await.unwrap().len(),
			2
		);
		assert_eq!(
			db.get_local_favorite_albums(&username).await.unwrap().len(),
			2
		);
		assert_eq!(
			db.get_local_favorite_artists(&username)
				.await
				.unwrap()
				.len(),
			1
		);

		db.unstar_tracks_local_batch(&username, &["101"])
			.await
			.expect("batch unstar tracks");
		db.unstar_albums_local_batch(&username, &["201", "202"])
			.await
			.expect("batch unstar albums");
		db.unstar_artists_local_batch(&username, &["301"])
			.await
			.expect("batch unstar artists");
		assert_eq!(
			db.get_local_favorite_tracks(&username).await.unwrap(),
			vec!["102"]
		);
		assert!(
			db.get_local_favorite_albums(&username)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			db.get_local_favorite_artists(&username)
				.await
				.unwrap()
				.is_empty()
		);

		let now = DateTime::<Utc>::from_timestamp_micros(Utc::now().timestamp_micros())
			.expect("timestamp");
		db.record_scrobbles_batch(
			&username,
			&[
				library::Play {
					track_id: "t1",
					played_at: now - chrono::Duration::minutes(2),
					album_id: 0,
					artist_id: 0,
				},
				library::Play {
					track_id: "t2",
					played_at: now - chrono::Duration::minutes(1),
					album_id: 0,
					artist_id: 0,
				},
				library::Play {
					track_id: "t1",
					played_at: now,
					album_id: 0,
					artist_id: 0,
				},
			],
		)
		.await
		.expect("batch scrobbles");
		let frequent = db
			.album_history(&username, true, false, 5)
			.await
			.expect("frequent");
		assert_eq!(frequent.len(), 2);
		assert_eq!(frequent[0].track_id.as_deref(), Some("t1"));

		let pl = db
			.create_local_playlist(&username, "Combined", None, &[])
			.await
			.expect("create playlist");
		let (empty_pl, empty_tracks) = db
			.get_local_playlist_with_tracks(pl.id, &username)
			.await
			.expect("get empty")
			.expect("exists");
		assert_eq!(empty_pl.song_count, 0);
		assert!(empty_tracks.is_empty());
		assert!(
			db.get_local_playlist_with_tracks(pl.id, &other_user)
				.await
				.expect("other user")
				.is_none()
		);

		let added = vec!["10".to_string(), "20".to_string(), "30".to_string()];
		db.update_local_playlist(
			pl.id,
			&username,
			None,
			None,
			LocalPlaylistTracks::Edit {
				remove: &[],
				add: &added,
			},
		)
		.await
		.expect("add batch");
		let (filled_pl, filled_tracks) = db
			.get_local_playlist_with_tracks(pl.id, &username)
			.await
			.expect("get filled")
			.expect("exists");
		assert_eq!(filled_pl.song_count, 3);
		assert_eq!(filled_tracks, added);
		let lists = db
			.get_local_playlists(&username)
			.await
			.expect("list playlists");
		assert_eq!(lists[0].track_ids, [10, 20, 30]);
	}
}
