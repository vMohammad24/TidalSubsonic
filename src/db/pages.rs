use super::DbManager;
use crate::tidal::{
	api::cache_ttl,
	media::Bytes,
	session::{CatalogPages, PageKey},
};
use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use sqlx::{Row, postgres::PgRow};
use std::time::Duration;
use tokio::time::timeout;

const BUDGET: Duration = Duration::from_millis(75);
const MAX_PAGES: i64 = 256;

fn digest(key: PageKey<'_>) -> [u8; 32] {
	let mut hash = Sha256::new();
	match key {
		PageKey::NextGenre(limit) => {
			hash.update(b"genre:1");
			hash.update(limit.to_be_bytes());
		}
		PageKey::Mix(id) => {
			hash.update(b"mix:1");
			hash.update(id.as_bytes());
		}
		PageKey::Playlist(id) => {
			hash.update(b"playlist:1");
			hash.update(id.as_bytes());
		}
		PageKey::Catalog {
			version,
			path,
			query,
		} => {
			hash.update(b"catalog:1");
			for part in [version, path]
				.into_iter()
				.chain(query.iter().flat_map(|&(k, v)| [k, v]))
			{
				hash.update((part.len() as u64).to_be_bytes());
				hash.update(part.as_bytes());
			}
		}
	}
	hash.finalize().into()
}

struct Payload(PgRow);

impl AsRef<[u8]> for Payload {
	fn as_ref(&self) -> &[u8] {
		self.0.try_get(0).unwrap_or_default()
	}
}

impl CatalogPages for DbManager {
	fn load<'a>(
		&'a self,
		account: i64,
		country: &'a str,
		key: PageKey<'a>,
	) -> BoxFuture<'a, Option<Bytes>> {
		Box::pin(async move {
			let sql = if matches!(key, PageKey::NextGenre(_)) {
				"DELETE FROM catalog_pages
				 WHERE tidal_user_id = $1::bigint::text AND country = $2 AND cache_key = $3
				   AND saved_at <= statement_timestamp()
				   AND saved_at > statement_timestamp() - $4::float8 * INTERVAL '1 second'
				 RETURNING payload"
			} else {
				"SELECT payload FROM catalog_pages
				 WHERE tidal_user_id = $1::bigint::text AND country = $2 AND cache_key = $3
				   AND saved_at <= statement_timestamp()
				   AND saved_at > statement_timestamp() - $4::float8 * INTERVAL '1 second'"
			};
			let key = digest(key);
			let read = sqlx::query(sql)
				.bind(account)
				.bind(country)
				.bind(key.as_slice())
				.bind(cache_ttl().as_secs_f64())
				.fetch_optional(&self.pool);
			let row = timeout(BUDGET, read).await.ok()?.ok()??;
			Some(Bytes::from_owner(Payload(row)))
		})
	}

	fn save<'a>(
		&'a self,
		account: i64,
		country: &'a str,
		key: PageKey<'a>,
		body: &'a [u8],
	) -> BoxFuture<'a, ()> {
		Box::pin(async move {
			let cap = match key {
				PageKey::NextGenre(_) => 256,
				PageKey::Mix(_) => 32 * 1024,
				PageKey::Playlist(_) => 2 * 1024 * 1024,
				PageKey::Catalog { .. } => 512 * 1024,
			};
			if body.len() > cap {
				return;
			}
			let key = digest(key);
			if body.is_empty() {
				let erase = sqlx::query(
					"DELETE FROM catalog_pages
					 WHERE tidal_user_id = $1::bigint::text AND country = $2 AND cache_key = $3",
				)
				.bind(account)
				.bind(country)
				.bind(key.as_slice())
				.execute(&self.pool);
				let _ = timeout(BUDGET, erase).await;
				return;
			}
			let write = sqlx::query(
				"WITH written AS (
				     INSERT INTO catalog_pages (tidal_user_id, country, cache_key, payload)
				     VALUES ($1::bigint::text, $2, $3, $4)
				     ON CONFLICT (tidal_user_id, country, cache_key) DO UPDATE
				     SET payload = EXCLUDED.payload, saved_at = EXCLUDED.saved_at,
				         write_id = EXCLUDED.write_id
				     WHERE catalog_pages.saved_at <= EXCLUDED.saved_at
				     RETURNING write_id
				 )
				 DELETE FROM catalog_pages WHERE write_id = ANY(ARRAY(
				     SELECT write_id FROM catalog_pages
				     WHERE write_id <= (SELECT write_id FROM written) - $5
				       AND NOT (tidal_user_id = $1::bigint::text AND country = $2 AND cache_key = $3)
				     ORDER BY write_id LIMIT 8 FOR UPDATE SKIP LOCKED
				 ))",
			)
			.bind(account)
			.bind(country)
			.bind(key.as_slice())
			.bind(body)
			.bind(MAX_PAGES)
			.execute(&self.pool);
			let _ = timeout(BUDGET, write).await;
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn page<'a>(query: &'a [(&'a str, &'a str)]) -> PageKey<'a> {
		PageKey::Catalog {
			version: "openapi",
			path: "/artists/5/relationships/tracks",
			query,
		}
	}

	#[sqlx::test]
	async fn a_random_genre_draw_can_only_supply_one_request(
		pool: sqlx::PgPool,
	) -> sqlx::Result<()> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1')")
			.execute(&db.pool)
			.await?;
		let key = PageKey::NextGenre(50);
		db.save(1, "US", key, b"Pop").await;
		assert!(db.load(1, "US", PageKey::NextGenre(100)).await.is_none());
		let (a, b) = tokio::join!(db.load(1, "US", key), db.load(1, "US", key));
		assert_ne!(a.is_some(), b.is_some());
		assert_eq!(a.or(b).as_deref(), Some(b"Pop".as_slice()));
		Ok(())
	}

	#[sqlx::test]
	async fn pages_isolate_accounts_markets_and_cursors(pool: sqlx::PgPool) -> sqlx::Result<()> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1'), ('2')")
			.execute(&db.pool)
			.await?;
		let key = page(&[("page[cursor]", "x+y")]);
		db.save(1, "US", key, b"first").await;
		assert_eq!(
			db.load(1, "US", key).await.as_deref(),
			Some(b"first".as_slice())
		);
		assert!(db.load(2, "US", key).await.is_none());
		assert!(db.load(1, "CA", key).await.is_none());
		assert!(db.load(1, "US", page(&[])).await.is_none());
		assert_ne!(digest(page(&[("a", "bc")])), digest(page(&[("ab", "c")])));
		db.save(1, "US", key, b"second").await;
		assert_eq!(
			db.load(1, "US", key).await.as_deref(),
			Some(b"second".as_slice())
		);
		sqlx::query("UPDATE catalog_pages SET saved_at = now() - INTERVAL '1 year'")
			.execute(&db.pool)
			.await?;
		assert!(db.load(1, "US", key).await.is_none());
		db.save(1, "US", key, b"").await;
		let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM catalog_pages")
			.fetch_one(&db.pool)
			.await?;
		assert_eq!(count, 0);
		Ok(())
	}

	#[sqlx::test]
	async fn pages_reject_large_payloads_and_evict_old_writes(
		pool: sqlx::PgPool,
	) -> sqlx::Result<()> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1')")
			.execute(&db.pool)
			.await?;
		let key = page(&[]);
		db.save(1, "DE", key, &vec![0; 512 * 1024 + 1]).await;
		assert!(db.load(1, "DE", key).await.is_none());
		db.save(1, "DE", key, b"first").await;
		sqlx::query("SELECT setval(pg_get_serial_sequence('catalog_pages', 'write_id'), $1)")
			.bind(MAX_PAGES)
			.execute(&db.pool)
			.await?;
		let playlist = PageKey::Playlist(uuid::Uuid::new_v4());
		db.save(1, "DE", playlist, b"playlist").await;
		assert!(db.load(1, "DE", key).await.is_none());
		assert!(db.load(1, "DE", playlist).await.is_some());
		sqlx::query("DELETE FROM tidal_tokens WHERE tidal_user_id = '1'")
			.execute(&db.pool)
			.await?;
		assert!(db.load(1, "DE", playlist).await.is_none());
		Ok(())
	}
}
