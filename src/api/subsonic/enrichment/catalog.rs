mod batch;

use super::{Fields, Ids, ItemKind, KINDS, Key};
use crate::tidal::api::{
	TidalApi, cache_ttl,
	catalog::{BATCH_SIZE, Kind, Metadata},
};
use futures_util::{StreamExt, stream};
use moka::sync::Cache;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};

const MAX_BATCHES_PER_KIND: usize = 6;
const MAX_IDS_PER_KIND: usize = MAX_BATCHES_PER_KIND * BATCH_SIZE;
const BUDGET: Duration = Duration::from_secs(2);
static PERMITS: Semaphore = Semaphore::const_new(8);
const LIST_WAIT: Duration = Duration::from_millis(160);
const LIST_FILL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Request {
	Detail,
	AlbumList,
	Playlist,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Scope {
	account: i64,
	country: Arc<str>,
	kind: ItemKind,
}

type CatalogCache = Cache<(Scope, i64), Fields>;

pub(super) fn remember_track(api: &TidalApi, id: i64, read: &dyn Fn() -> Option<Metadata>) {
	let Some(account) = api.user_id() else { return };
	let scope = Scope {
		account,
		country: api.catalog_country(),
		kind: ItemKind::Song,
	};
	CATALOG.optionally_get_with((scope, id), || {
		read().map(|metadata| Fields::new(ItemKind::Song, metadata))
	});
}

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

async fn dispatch(api: &TidalApi, scope: &Scope, queue: &batch::Queue, ticket: &batch::Ticket) {
	tokio::time::sleep(Duration::from_millis(4)).await;
	let Ok(_permit) = PERMITS.acquire().await else {
		return;
	};
	let Some(ids) = queue.seal(ticket) else {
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
}

async fn request(api: &TidalApi, scope: &Scope, page: &[i64]) {
	let queue = batch::Queue::for_scope(scope);
	let tickets = queue.subscribe(page);
	let queue = &queue;
	stream::iter(tickets)
		.for_each_concurrent(4, |ticket| async move {
			ticket
				.done
				.get_or_init(|| dispatch(api, scope, queue, &ticket))
				.await;
		})
		.await;
}

fn fill_list(api: &TidalApi, scope: &Scope, ids: &[i64]) -> Vec<batch::Ticket> {
	if ids.is_empty() {
		return Vec::new();
	}
	let queue = batch::Queue::for_scope(scope);
	let tickets = queue.subscribe(ids);
	let deadline = Instant::now() + LIST_FILL;
	for ticket in &tickets {
		ticket.schedule(deadline, |ticket| {
			let api = api.clone();
			let scope = scope.clone();
			let queue = Arc::clone(&queue);
			async move { dispatch(&api, &scope, &queue, &ticket).await }
		});
	}
	tickets
}

async fn wait_for_list(tickets: &[batch::Ticket]) {
	let _ = timeout(LIST_WAIT, async {
		for ticket in tickets {
			ticket.wait_for_fill().await;
		}
	})
	.await;
}

pub(in crate::api::subsonic) struct AlbumListPrefetch {
	_tickets: Vec<batch::Ticket>,
}

pub(super) fn prime_album_list(api: &TidalApi, ids: &[i64]) -> Option<AlbumListPrefetch> {
	if ids.len() > MAX_IDS_PER_KIND {
		return None;
	}
	let account = api.user_id()?;
	let mut key = (
		Scope {
			account,
			country: api.catalog_country(),
			kind: ItemKind::Album,
		},
		0,
	);
	let mut pending = [0; MAX_IDS_PER_KIND];
	let mut len = 0;
	for &id in ids {
		key.1 = id;
		if id > 0 && !CATALOG.contains_key(&key) && !ABSENT.contains_key(&key) {
			pending[len] = id;
			len += 1;
		}
	}
	(len > 0).then(|| AlbumListPrefetch {
		_tickets: fill_list(api, &key.0, &pending[..len]),
	})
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
	if !CATALOG.contains_key(&key) && !ABSENT.contains_key(&key) {
		request(api, &scope, &[album_id]).await;
	}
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
	for id in ids.take(MAX_IDS_PER_KIND) {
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

pub(super) async fn load(api: &TidalApi, ids: &Ids, mode: Request) -> HashMap<Key, Fields> {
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
			} else if pending.len() < MAX_IDS_PER_KIND && !ABSENT.contains_key(&lookup) {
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
	if mode == Request::Playlist {
		let (scope, pending) = &missing[ItemKind::Song as usize];
		fill_list(api, scope, pending);
		return result;
	}
	if mode == Request::AlbumList {
		let (scope, pending) = &missing[ItemKind::Album as usize];
		if pending.is_empty() {
			return result;
		}
		let tickets = fill_list(api, scope, pending);
		wait_for_list(&tickets).await;
	} else {
		let batches = (0..MAX_BATCHES_PER_KIND).flat_map(|page| {
			missing.iter().filter_map(move |(scope, ids)| {
				let tail = ids.get(page * BATCH_SIZE..)?;
				(!tail.is_empty()).then(|| (scope, &tail[..tail.len().min(BATCH_SIZE)]))
			})
		});
		let fetch =
			stream::iter(batches).for_each_concurrent(4, |(scope, page)| request(api, scope, page));
		let _ = timeout(BUDGET, fetch).await;
	}
	for (scope, pending) in missing {
		let mut lookup = (scope, 0);
		let capped = mode == Request::AlbumList && pending.len() == MAX_IDS_PER_KIND;
		let refresh = if capped {
			ids.catalog(lookup.0.kind)
		} else {
			&pending
		};
		for &id in refresh {
			if capped && result.contains_key(&(lookup.0.kind, id)) {
				continue;
			}
			lookup.1 = id;
			if let Some(fields) = CATALOG.get(&lookup) {
				result.insert((lookup.0.kind, id), fields);
			}
		}
	}
	result
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::session::{Session, SessionOptions};

	#[tokio::test]
	async fn embedded_track_fields_fill_only_the_requesting_account_once() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973121);
		let api = TidalApi::new(Arc::new(session), false);
		let mut scope = Scope {
			account: 973121,
			country: api.catalog_country(),
			kind: ItemKind::Song,
		};
		remember_track(&api, 42, &|| None);
		assert!(!CATALOG.contains_key(&(scope.clone(), 42)));
		remember_track(&api, 42, &|| Some(Metadata::default()));
		remember_track(&api, 42, &|| panic!("duplicate conversion"));
		assert!(CATALOG.contains_key(&(scope.clone(), 42)));
		scope.account += 1;
		assert!(!CATALOG.contains_key(&(scope, 42)));
	}

	#[tokio::test]
	async fn large_playlists_use_ready_fields_without_waiting_for_the_next_batch() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973122);
		let api = TidalApi::new(Arc::new(session), false);
		let scope = Scope {
			account: 973122,
			country: api.catalog_country(),
			kind: ItemKind::Song,
		};
		let mut ids = Ids::default();
		ids.history[ItemKind::Song as usize] = vec![11, 12];
		ids.needs_catalog[ItemKind::Song as usize] = true;
		CATALOG.insert((scope.clone(), 11), Fields::Empty);
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&[12]);
		let (release, resume) = tokio::sync::oneshot::channel();
		tickets[0].schedule(Instant::now() + LIST_FILL, |_| async move {
			resume.await.expect("resume fill");
			CATALOG.insert((scope, 12), Fields::Empty);
		});
		let result = timeout(LIST_WAIT, load(&api, &ids, Request::Playlist))
			.await
			.expect("cached fields available before the fill");
		assert!(result.contains_key(&(ItemKind::Song, 11)));
		assert!(!result.contains_key(&(ItemKind::Song, 12)));
		release.send(()).expect("fill still running");
		timeout(Duration::from_secs(1), tickets[0].wait_for_fill())
			.await
			.expect("fill completes");
		assert_eq!(load(&api, &ids, Request::Playlist).await.len(), 2);
	}

	#[tokio::test]
	async fn oversized_lists_skip_priming_and_pick_up_concurrent_fills_beyond_the_cap() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973102);
		let api = TidalApi::new(Arc::new(session), false);
		let scope = Scope {
			account: 973102,
			country: api.catalog_country(),
			kind: ItemKind::Album,
		};
		let last = MAX_IDS_PER_KIND as i64 + 1;
		let mut page: Vec<_> = (1..=last).rev().collect();
		assert!(prime_album_list(&api, &page).is_none());
		page.reverse();
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&page[..MAX_IDS_PER_KIND]);
		assert_eq!(tickets.len(), MAX_BATCHES_PER_KIND);
		for ticket in &tickets[1..] {
			ticket.done.set(()).expect("ready batch");
		}
		tickets[0].schedule(Instant::now() + LIST_FILL, |_| async move {
			CATALOG.insert((scope, last), Fields::Empty);
		});
		let mut ids = Ids::default();
		ids.history[ItemKind::Album as usize] = page;
		ids.needs_catalog[ItemKind::Album as usize] = true;
		let result = load(&api, &ids, Request::AlbumList).await;
		assert!(result.contains_key(&(ItemKind::Album, last)));
	}

	#[tokio::test]
	async fn album_lists_keep_cached_fields_while_a_shared_fill_outlives_the_wait() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973101);
		let api = TidalApi::new(Arc::new(session), false);
		let scope = Scope {
			account: 973101,
			country: api.catalog_country(),
			kind: ItemKind::Album,
		};
		let mut ids = Ids::default();
		ids.history[ItemKind::Album as usize] = vec![11, 12];
		ids.needs_catalog[ItemKind::Album as usize] = true;
		CATALOG.insert((scope.clone(), 11), Fields::Empty);
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&[12]);
		let (release, resume) = tokio::sync::oneshot::channel();
		tickets[0].schedule(Instant::now() + LIST_FILL, |_| async move {
			resume.await.expect("resume fill");
			CATALOG.insert((scope, 12), Fields::Empty);
		});
		let _prefetch = prime_album_list(&api, &[11, 12]);
		let (first, second) = timeout(Duration::from_secs(1), async {
			tokio::join!(
				load(&api, &ids, Request::AlbumList),
				load(&api, &ids, Request::AlbumList)
			)
		})
		.await
		.expect("list wait is bounded");
		for result in [first, second] {
			assert_eq!(result.len(), 1);
			assert!(result.contains_key(&(ItemKind::Album, 11)));
		}
		assert!(!tickets[0].done.initialized());
		release.send(()).expect("fill still running");
		timeout(Duration::from_secs(1), tickets[0].wait_for_fill())
			.await
			.expect("fill completes");
		assert!(tickets[0].done.initialized());
		assert_eq!(load(&api, &ids, Request::AlbumList).await.len(), 2);
	}

	#[tokio::test]
	async fn a_failed_prefetch_is_retried_only_after_the_page_finishes() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973103);
		let api = TidalApi::new(Arc::new(session), false);
		let scope = Scope {
			account: 973103,
			country: api.catalog_country(),
			kind: ItemKind::Album,
		};
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&[13]);
		tickets[0].done.set(()).expect("finished without metadata");
		let prefetch = prime_album_list(&api, &[13]);
		drop(tickets);
		assert!(queue.subscribe(&[13])[0].done.initialized());
		drop(prefetch);
		assert!(!queue.subscribe(&[13])[0].done.initialized());
	}

	#[tokio::test]
	async fn a_timed_out_fill_leaves_the_ticket_available_for_detail_requests() {
		let ticket = batch::Ticket::default();
		ticket.schedule(Instant::now() + Duration::from_millis(10), |_| {
			std::future::pending()
		});
		timeout(Duration::from_secs(1), ticket.wait_for_fill())
			.await
			.expect("fill deadline");
		assert!(!ticket.done.initialized());
		ticket.done.get_or_init(|| async {}).await;
		assert!(ticket.done.initialized());
	}
}
