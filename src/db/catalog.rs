use super::{DbManager, library::ItemKind};
use crate::tidal::api::catalog::Metadata;
use futures_util::TryStreamExt;
use sqlx::Row;
use std::time::{Duration, Instant};
use tokio::time::timeout;

const BUDGET: Duration = Duration::from_millis(75);
const MAX_WRITES: i64 = 16_384;
const MAX_BYTES: usize = 32 * 1024;

impl DbManager {
	pub(crate) async fn load_catalog(
		&self,
		account: i64,
		country: &str,
		kind: ItemKind,
		ids: &[i64],
		ttl: Duration,
	) -> Vec<(i64, Metadata, Duration)> {
		if ids.is_empty() || ttl.is_zero() {
			return Vec::new();
		}
		let started = Instant::now();
		let read = async {
			let mut rows = sqlx::query(
				"SELECT entity_id, payload,
				        $5::float8 - EXTRACT(EPOCH FROM statement_timestamp() - saved_at)::float8
				 FROM catalog_cache
				 WHERE tidal_user_id = $1::bigint::text AND country = $2 AND kind = $3
				   AND entity_id = ANY($4) AND saved_at <= statement_timestamp()
				   AND EXTRACT(EPOCH FROM statement_timestamp() - saved_at) < $5::float8",
			)
			.bind(account)
			.bind(country)
			.bind(kind)
			.bind(ids)
			.bind(ttl.as_secs_f64())
			.fetch(&self.pool);
			let mut hits = Vec::new();
			while let Some(row) = rows.try_next().await? {
				let remaining = Duration::try_from_secs_f64(row.try_get(2)?)
					.unwrap_or(ttl)
					.saturating_sub(started.elapsed());
				if !remaining.is_zero()
					&& let Ok(metadata) = serde_json::from_slice(row.try_get(1)?)
				{
					hits.push((row.try_get(0)?, metadata, remaining));
				}
			}
			Ok::<_, sqlx::Error>(hits)
		};
		match timeout(BUDGET, read).await {
			Ok(Ok(hits)) => hits,
			_ => Vec::new(),
		}
	}

	pub(crate) async fn save_catalog(
		&self,
		account: i64,
		country: &str,
		kind: ItemKind,
		entries: &[(i64, Metadata)],
	) {
		let (ids, payloads): (Vec<_>, Vec<_>) = entries
			.iter()
			.filter(|(id, _)| *id > 0)
			.filter_map(|(id, item)| {
				let payload = serde_json::to_vec(item).ok()?;
				(payload.len() <= MAX_BYTES).then_some((*id, payload))
			})
			.unzip();
		if ids.is_empty() {
			return;
		}
		let write = sqlx::query(
			"WITH written AS (
			     INSERT INTO catalog_cache (tidal_user_id, country, kind, entity_id, payload)
			     SELECT DISTINCT ON (id) $1::bigint::text, $2, $3, id, payload
			     FROM unnest($4::bigint[], $5::bytea[]) WITH ORDINALITY AS batch(id, payload, n)
			     ORDER BY id, n DESC
			     ON CONFLICT (tidal_user_id, country, kind, entity_id) DO UPDATE
			     SET payload = EXCLUDED.payload, saved_at = EXCLUDED.saved_at,
			         write_id = EXCLUDED.write_id
			     WHERE catalog_cache.saved_at <= EXCLUDED.saved_at
			     RETURNING write_id
			 )
			 DELETE FROM catalog_cache WHERE write_id = ANY(ARRAY(
			     SELECT write_id FROM catalog_cache
			     WHERE write_id <= (SELECT MAX(write_id) FROM written) - $6
			       AND NOT (tidal_user_id = $1::bigint::text AND country = $2 AND kind = $3
			                AND entity_id = ANY($4))
			     ORDER BY write_id LIMIT cardinality($4) + 16 FOR UPDATE SKIP LOCKED
			 ))",
		)
		.bind(account)
		.bind(country)
		.bind(kind)
		.bind(ids)
		.bind(payloads)
		.bind(MAX_WRITES)
		.execute(&self.pool);
		let _ = timeout(BUDGET, write).await;
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::api::catalog::Credit;

	const TTL: Duration = Duration::from_secs(300);

	fn entry(id: i64, name: &str) -> (i64, Metadata) {
		(
			id,
			Metadata {
				genres: vec![name.into()],
				credits: vec![Credit {
					name: "Artist".into(),
					role: "Composer".into(),
					artist_id: Some("12".into()),
				}],
				..Default::default()
			},
		)
	}

	#[sqlx::test]
	async fn catalog_separates_accounts_markets_and_kinds(pool: sqlx::PgPool) -> sqlx::Result<()> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1'), ('2')")
			.execute(&db.pool)
			.await?;
		let scopes = [
			(1, "US", ItemKind::Song, "A"),
			(1, "DE", ItemKind::Song, "B"),
			(1, "US", ItemKind::Album, "C"),
			(2, "US", ItemKind::Song, "D"),
		];
		for (account, market, kind, genre) in scopes {
			db.save_catalog(account, market, kind, &[entry(5, genre)])
				.await;
		}
		for (account, market, kind, genre) in scopes {
			let hits = db.load_catalog(account, market, kind, &[5, 6], TTL).await;
			assert_eq!(hits.len(), 1);
			assert_eq!(hits[0].0, 5);
			assert_eq!(hits[0].1.genres[0].as_ref(), genre);
			assert_eq!(hits[0].1.credits[0].artist_id.as_deref(), Some("12"));
		}
		sqlx::query("DELETE FROM tidal_tokens WHERE tidal_user_id = '1'")
			.execute(&db.pool)
			.await?;
		let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM catalog_cache")
			.fetch_one(&db.pool)
			.await?;
		assert_eq!(remaining, 1);
		assert_eq!(
			db.load_catalog(2, "US", ItemKind::Song, &[5], TTL)
				.await
				.len(),
			1
		);
		Ok(())
	}

	#[sqlx::test]
	async fn catalog_observes_current_ttl_and_skips_corrupt_rows(
		pool: sqlx::PgPool,
	) -> sqlx::Result<()> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1')")
			.execute(&db.pool)
			.await?;
		db.save_catalog(1, "US", ItemKind::Song, &[entry(1, "A"), entry(2, "B")])
			.await;
		sqlx::query(
			"UPDATE catalog_cache SET saved_at = statement_timestamp() - INTERVAL '2 minutes',
			 payload = CASE WHEN entity_id = 1 THEN payload ELSE 'bad'::bytea END",
		)
		.execute(&db.pool)
		.await?;
		let read = |ttl| db.load_catalog(1, "US", ItemKind::Song, &[1, 2], ttl);
		assert!(read(Duration::ZERO).await.is_empty());
		assert!(read(Duration::from_secs(60)).await.is_empty());
		let hits = read(TTL).await;
		assert_eq!(hits.len(), 1);
		assert_eq!(hits[0].0, 1);
		assert!((175..=180).contains(&hits[0].2.as_secs()));
		Ok(())
	}

	#[sqlx::test]
	async fn catalog_trims_old_writes_and_preserves_refreshed_items(
		pool: sqlx::PgPool,
	) -> sqlx::Result<()> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1')")
			.execute(&db.pool)
			.await?;
		sqlx::query(
			"INSERT INTO catalog_cache (tidal_user_id, country, kind, entity_id, payload)
			 SELECT '1', 'US', 0, id, '{}'::bytea FROM generate_series(1, $1::bigint) AS id",
		)
		.bind(MAX_WRITES)
		.execute(&db.pool)
		.await?;
		let entries = [entry(1, "A"), entry(1, "B"), entry(MAX_WRITES + 1, "C")];
		db.save_catalog(1, "US", ItemKind::Song, &entries).await;
		let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM catalog_cache")
			.fetch_one(&db.pool)
			.await?;
		assert_eq!(count, MAX_WRITES);
		let hits = db.load_catalog(1, "US", ItemKind::Song, &[1, 2], TTL).await;
		assert_eq!(hits.len(), 1);
		assert_eq!(hits[0].0, 1);
		assert_eq!(hits[0].1.genres[0].as_ref(), "B");
		Ok(())
	}
}
