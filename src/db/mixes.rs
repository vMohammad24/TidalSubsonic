use super::DbManager;
use crate::tidal::{
	api::{MixTotals, MixTotalsStore},
	models::MixPlaylistInfo,
};
use sqlx::{Row, postgres::PgRow};

impl MixTotalsStore for DbManager {
	async fn load(&self, user_id: i64, country: &str) -> Vec<MixTotals> {
		let result = sqlx::query(
			"SELECT m.id, m.updated, m.count, m.duration FROM mix_totals
			 CROSS JOIN LATERAL unnest(ids, last_updated, song_counts, durations)
			 AS m(id, updated, count, duration)
			 WHERE tidal_user_id = $1::bigint::text AND country = $2",
		)
		.bind(user_id)
		.bind(country)
		.try_map(|row: PgRow| {
			Ok(MixTotals {
				id: row.try_get(0)?,
				last_updated: row.try_get(1)?,
				song_count: row.try_get(2)?,
				duration_secs: row.try_get(3)?,
			})
		})
		.fetch_all(&self.pool)
		.await;
		match result {
			Ok(totals) => totals,
			Err(error) => {
				tracing::debug!(%error, "Failed to load mix totals");
				Vec::new()
			}
		}
	}

	async fn save(&self, user_id: i64, country: &str, mixes: &[MixPlaylistInfo]) {
		let mut ids = Vec::with_capacity(mixes.len());
		let mut updated = Vec::with_capacity(mixes.len());
		let mut counts = Vec::with_capacity(mixes.len());
		let mut durations = Vec::with_capacity(mixes.len());
		for mix in mixes {
			let Some(stamp) = mix.last_updated.as_deref() else {
				return;
			};
			if stamp.is_empty()
				|| mix.id.is_empty()
				|| mix.song_count <= 0
				|| mix.duration_secs <= 0
			{
				return;
			}
			ids.push(mix.id.as_str());
			updated.push(stamp);
			counts.push(mix.song_count);
			durations.push(mix.duration_secs);
		}
		if let Err(error) = sqlx::query(
			"INSERT INTO mix_totals AS t
			 (tidal_user_id, country, ids, last_updated, song_counts, durations)
			 VALUES ($1::bigint::text, $2, $3, $4, $5, $6)
			 ON CONFLICT (tidal_user_id, country) DO UPDATE
			 SET ids = EXCLUDED.ids, last_updated = EXCLUDED.last_updated,
			     song_counts = EXCLUDED.song_counts, durations = EXCLUDED.durations
			 WHERE (t.ids, t.last_updated, t.song_counts, t.durations) IS DISTINCT FROM
			       (EXCLUDED.ids, EXCLUDED.last_updated, EXCLUDED.song_counts, EXCLUDED.durations)",
		)
		.bind(user_id)
		.bind(country)
		.bind(ids)
		.bind(updated)
		.bind(counts)
		.bind(durations)
		.execute(&self.pool)
		.await
		{
			tracing::debug!(%error, "Failed to save mix totals");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn mix(id: &str, song_count: i32) -> MixPlaylistInfo {
		MixPlaylistInfo {
			id: id.into(),
			name: String::new(),
			description: None,
			cover_art: None,
			created: None,
			last_updated: Some("2026-12-28T00:00:00Z".into()),
			public_playlist: None,
			song_count,
			duration_secs: i64::from(song_count) * 180,
		}
	}

	#[sqlx::test]
	async fn mix_totals_follow_account_and_market_boundaries(
		pool: sqlx::PgPool,
	) -> Result<(), sqlx::Error> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1'), ('2')")
			.execute(&db.pool)
			.await?;
		db.save(1, "US", &[mix("a", 40)]).await;
		db.save(1, "DE", &[mix("a", 30)]).await;
		db.save(2, "US", &[mix("a", 20)]).await;
		assert_eq!(db.load(1, "US").await[0].song_count, 40);
		assert_eq!(db.load(1, "DE").await[0].song_count, 30);
		assert!(db.load(2, "DE").await.is_empty());
		sqlx::query("DELETE FROM tidal_tokens WHERE tidal_user_id = '1'")
			.execute(&db.pool)
			.await?;
		assert!(db.load(1, "US").await.is_empty());
		assert!(db.load(1, "DE").await.is_empty());
		assert_eq!(db.load(2, "US").await[0].song_count, 20);
		Ok(())
	}

	#[sqlx::test]
	async fn only_complete_mix_snapshots_replace_previous_totals(
		pool: sqlx::PgPool,
	) -> Result<(), sqlx::Error> {
		let db = DbManager { pool };
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('1')")
			.execute(&db.pool)
			.await?;
		db.save(1, "US", &[mix("old", 10), mix("a", 20)]).await;
		db.save(1, "US", &[mix("a", 30), mix("b", 0)]).await;
		let original = db.load(1, "US").await;
		assert_eq!(original.len(), 2);
		assert!(original.iter().any(|m| m.id == "a" && m.song_count == 20));
		db.save(1, "US", &[mix("a", 40)]).await;
		let totals = db.load(1, "US").await;
		assert_eq!(totals.len(), 1);
		assert_eq!(totals[0].id, "a");
		assert_eq!(totals[0].last_updated, "2026-12-28T00:00:00Z");
		assert_eq!(totals[0].song_count, 40);
		assert_eq!(totals[0].duration_secs, 7200);
		db.save(1, "US", &[]).await;
		assert!(db.load(1, "US").await.is_empty());
		Ok(())
	}
}
