mod batch;

use super::{Fields, Ids, ItemKind, KINDS, Key};
use crate::tidal::api::{
	TidalApi, cache_ttl,
	catalog::{BATCH_SIZE, Kind},
};
use futures_util::{StreamExt, stream};
use moka::sync::Cache;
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

type CatalogCache = Cache<(Scope, i64), Fields>;

static CATALOG: LazyLock<CatalogCache> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(32 * 1024 * 1024)
		.weigher(|_: &(Scope, i64), value: &Fields| {
			value
				.weight()
				.saturating_add(size_of::<(Scope, i64)>() as u32)
		})
		.time_to_live(cache_ttl())
		.build()
});

static ABSENT: LazyLock<Cache<(Scope, i64), ()>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(4096)
		.time_to_live(Duration::from_secs(15))
		.build()
});

async fn request(api: &TidalApi, scope: &Scope, page: &[i64]) {
	let queue = batch::Queue::for_scope(scope);
	let tickets = queue.subscribe(page);
	let queue = &queue;
	stream::iter(tickets)
		.for_each_concurrent(4, |ticket| async move {
			ticket
				.get_or_init(|| async {
					tokio::time::sleep(Duration::from_millis(4)).await;
					let Ok(_permit) = PERMITS.acquire().await else {
						return;
					};
					let Some(ids) = queue.seal(&ticket) else {
						return;
					};
					let mut key = (scope.clone(), 0);
					let mut pending = [0; BATCH_SIZE];
					let mut len = 0;
					for &id in ids.iter() {
						key.1 = id;
						if !CATALOG.contains_key(&key) && !ABSENT.contains_key(&key) {
							pending[len] = id;
							len += 1;
						}
					}
					if len > 0 {
						fetch(api, scope, &pending[..len]).await;
					}
				})
				.await;
		})
		.await;
}

async fn fetch(api: &TidalApi, scope: &Scope, page: &[i64]) {
	let kind = match scope.kind {
		ItemKind::Song => Kind::Track,
		ItemKind::Album => Kind::Album,
		ItemKind::Artist => Kind::Artist,
	};
	match api.catalog_metadata(kind, page).await {
		Ok(items) => {
			let mut found = [false; BATCH_SIZE];
			for (id, metadata) in items {
				if let Ok(i) = page.binary_search(&id) {
					found[i] = true;
					CATALOG.insert((scope.clone(), id), Fields::new(scope.kind, metadata));
				}
			}
			for (&id, covered) in page.iter().zip(found) {
				if !covered {
					ABSENT.insert((scope.clone(), id), ());
				}
			}
		}
		Err(error) => {
			tracing::debug!(?kind, count = page.len(), %error, "Skipped optional catalog metadata")
		}
	}
}

pub(super) async fn prime_album(api: &TidalApi, album_id: i64) {
	let Some(account) = api.user_id() else { return };
	let scope = Scope {
		account,
		country: api.catalog_country(),
		kind: ItemKind::Album,
	};
	let key = (scope.clone(), album_id);
	let album = match CATALOG.get(&key) {
		Some(album) => album,
		None if ABSENT.contains_key(&key) => return,
		None => {
			request(api, &scope, &[album_id]).await;
			let Some(album) = CATALOG.get(&key) else {
				return;
			};
			album
		}
	};
	prime_songs(api, album.track_ids().iter().copied()).await;
}

pub(super) async fn prime_songs(api: &TidalApi, ids: impl Iterator<Item = i64>) {
	let Some(account) = api.user_id() else { return };
	let scope = Scope {
		account,
		country: api.catalog_country(),
		kind: ItemKind::Song,
	};
	let mut key = (scope.clone(), 0);
	let mut missing = Vec::new();
	for id in ids.take(MAX_BATCHES_PER_KIND * BATCH_SIZE) {
		key.1 = id;
		if !CATALOG.contains_key(&key) && !ABSENT.contains_key(&key) {
			missing.push(id);
		}
	}
	if missing.is_empty() {
		return;
	}
	missing.sort_unstable();
	missing.dedup();
	stream::iter(missing.chunks(BATCH_SIZE))
		.for_each_concurrent(2, |page| request(api, &scope, page))
		.await;
}

pub(super) async fn load(api: &TidalApi, ids: &Ids) -> HashMap<Key, Fields> {
	let mut result = HashMap::new();
	if !ids.needs_catalog.contains(&true) {
		return result;
	}
	let Some(account) = api.user_id() else {
		return result;
	};
	let country = api.catalog_country();
	let lookups: usize = KINDS.iter().map(|&kind| ids.catalog(kind).len()).sum();
	result.reserve(lookups);
	let missing = KINDS.map(|kind| {
		let scope = Scope {
			account,
			country: Arc::clone(&country),
			kind,
		};
		let mut pending = Vec::new();
		let mut lookup = (scope.clone(), 0);
		let requested = ids.catalog(kind);
		for &id in requested {
			lookup.1 = id;
			if let Some(fields) = CATALOG.get(&lookup) {
				result.insert((kind, id), fields);
			} else if pending.len() < MAX_BATCHES_PER_KIND * BATCH_SIZE
				&& !ABSENT.contains_key(&lookup)
			{
				pending.push(id);
			}
		}
		(scope, pending)
	});

	let hits = result.len();
	api.observe_catalog_cache(hits as u64, (lookups - hits) as u64, CATALOG.entry_count());
	if hits == lookups {
		return result;
	}
	let batches = (0..MAX_BATCHES_PER_KIND).flat_map(|page| {
		missing.iter().filter_map(move |(scope, ids)| {
			let tail = ids.get(page * BATCH_SIZE..)?;
			(!tail.is_empty()).then(|| (scope, &tail[..tail.len().min(BATCH_SIZE)]))
		})
	});
	let fetch =
		stream::iter(batches).for_each_concurrent(4, |(scope, page)| request(api, scope, page));
	let _ = tokio::time::timeout(BUDGET, fetch).await;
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
