use super::{Fields, Ids, ItemKind, KINDS, Key};
use crate::tidal::api::{
	TidalApi, cache_ttl,
	catalog::{BATCH_SIZE, Kind},
};
use futures_util::{StreamExt, stream};
use moka::{future::Cache as AsyncCache, sync::Cache};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Semaphore;

const MAX_BATCHES_PER_KIND: usize = 6;
const BUDGET: Duration = Duration::from_secs(2);
static PERMITS: Semaphore = Semaphore::const_new(8);

#[derive(Clone, PartialEq, Eq, Hash)]
struct Scope {
	account: i64,
	country: Arc<str>,
	kind: ItemKind,
}

type CatalogCache = Cache<(Scope, i64), Arc<Fields>>;
type Flights = AsyncCache<(Scope, Box<[i64]>), ()>;

static CATALOG: LazyLock<CatalogCache> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(32 * 1024 * 1024)
		.weigher(|_, value: &Arc<Fields>| value.weight())
		.time_to_live(cache_ttl())
		.build()
});

static REQUESTS: LazyLock<Flights> = LazyLock::new(|| {
	AsyncCache::builder()
		.max_capacity(256)
		.time_to_live(Duration::from_secs(3))
		.build()
});

async fn request(api: &TidalApi, scope: &Scope, page: &[i64]) {
	let kind = match scope.kind {
		ItemKind::Song => Kind::Track,
		ItemKind::Album => Kind::Album,
		ItemKind::Artist => Kind::Artist,
	};
	REQUESTS
		.get_with((scope.clone(), page.into()), async {
			let Ok(_permit) = PERMITS.acquire().await else {
				return;
			};
			match api.catalog_metadata(kind, page).await {
				Ok(items) => {
					for (id, metadata) in items {
						if page.binary_search(&id).is_ok() {
							CATALOG.insert((scope.clone(), id), Arc::new(Fields::from(metadata)));
						}
					}
				}
				Err(error) => {
					tracing::debug!(?kind, count = page.len(), %error, "Skipped optional catalog metadata")
				}
			}
		})
		.await;
}

pub(super) async fn prime_album(api: &TidalApi, album_id: i64) {
	let Some(account) = api.user_id() else { return };
	let mut scope = Scope {
		account,
		country: api.catalog_country(),
		kind: ItemKind::Album,
	};
	let key = (scope.clone(), album_id);
	let album = match CATALOG.get(&key) {
		Some(album) => album,
		None => {
			request(api, &scope, &[album_id]).await;
			let Some(album) = CATALOG.get(&key) else {
				return;
			};
			album
		}
	};
	scope.kind = ItemKind::Song;
	let mut key = (scope.clone(), 0);
	let mut missing = Vec::new();
	for &id in album
		.track_ids
		.iter()
		.take(MAX_BATCHES_PER_KIND * BATCH_SIZE)
	{
		key.1 = id;
		if !CATALOG.contains_key(&key) {
			missing.push(id);
		}
	}
	if missing.is_empty() {
		return;
	}
	missing.sort_unstable();
	missing.dedup();
	for page in missing.chunks(BATCH_SIZE).take(MAX_BATCHES_PER_KIND) {
		request(api, &scope, page).await;
	}
}

pub(super) async fn load(api: &TidalApi, ids: &Ids) -> HashMap<Key, Arc<Fields>> {
	let mut result = HashMap::new();
	if !ids.needs_catalog.contains(&true) {
		return result;
	}
	let Some(account) = api.user_id() else {
		return result;
	};
	let country = api.catalog_country();
	let mut lookups = 0;
	let missing = KINDS.map(|kind| {
		let scope = Scope {
			account,
			country: Arc::clone(&country),
			kind,
		};
		let mut pending = Vec::new();
		let mut lookup = (scope.clone(), 0);
		let requested = ids.catalog(kind);
		lookups += requested.len();
		for &id in requested {
			lookup.1 = id;
			if let Some(fields) = CATALOG.get(&lookup) {
				result.insert((kind, id), fields);
			} else if pending.len() < MAX_BATCHES_PER_KIND * BATCH_SIZE {
				pending.push(id);
			}
		}
		(scope, pending)
	});

	let batches = (0..MAX_BATCHES_PER_KIND).flat_map(|page| {
		missing.iter().filter_map(move |(scope, ids)| {
			let tail = ids.get(page * BATCH_SIZE..)?;
			(!tail.is_empty()).then(|| (scope, &tail[..tail.len().min(BATCH_SIZE)]))
		})
	});
	let fetch =
		stream::iter(batches).for_each_concurrent(4, |(scope, page)| request(api, scope, page));
	let _ = tokio::time::timeout(BUDGET, fetch).await;
	let hits = result.len();
	api.observe_catalog_cache(hits as u64, (lookups - hits) as u64, CATALOG.entry_count());
	for (scope, pending) in missing {
		let mut lookup = (scope, 0);
		for id in pending {
			lookup.1 = id;
			if let Some(fields) = CATALOG.get(&lookup) {
				result.insert((lookup.0.kind, id), fields);
			}
		}
	}
	result
}
