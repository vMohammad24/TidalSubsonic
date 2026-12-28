mod batch;
mod search;

pub(in crate::api::subsonic) use search::SearchPreview;

use super::{Fields, Ids, ItemKind, KINDS, Key, SubsonicContext};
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
pub(in crate::api::subsonic) const MAX_IDS_PER_KIND: usize = MAX_BATCHES_PER_KIND * BATCH_SIZE;
const BUDGET: Duration = Duration::from_secs(2);
static PERMITS: Semaphore = Semaphore::const_new(8);
const LIST_WAIT: Duration = Duration::from_millis(160);
const LIST_FILL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(super) enum Request<'a, 'b> {
	Search(&'a SearchPreview<'b>),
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

type CatalogCache = Cache<(Scope, i64), Cached>;

#[derive(Clone)]
struct Cached {
	fields: Fields,
	ttl: Duration,
}

impl From<Fields> for Cached {
	fn from(fields: Fields) -> Self {
		Self {
			fields,
			ttl: cache_ttl(),
		}
	}
}

struct Expiry;

impl moka::Expiry<(Scope, i64), Cached> for Expiry {
	fn expire_after_create(
		&self,
		_: &(Scope, i64),
		value: &Cached,
		_: std::time::Instant,
	) -> Option<Duration> {
		Some(value.ttl)
	}

	fn expire_after_update(
		&self,
		_: &(Scope, i64),
		value: &Cached,
		_: std::time::Instant,
		_: Option<Duration>,
	) -> Option<Duration> {
		Some(value.ttl)
	}
}

pub(super) fn remember_track(api: &TidalApi, id: i64, read: &dyn Fn() -> Option<Metadata>) {
	let Some(account) = api.user_id() else { return };
	let scope = Scope {
		account,
		country: api.catalog_country(),
		kind: ItemKind::Song,
	};
	CATALOG.optionally_get_with((scope, id), || {
		read().map(|metadata| Fields::new(ItemKind::Song, metadata).into())
	});
}

pub(super) fn remember_artist_roles(api: &TidalApi, id: i64, roles: &[String]) {
	let Some(account) = api.user_id() else { return };
	let scope = Scope {
		account,
		country: api.catalog_country(),
		kind: ItemKind::Artist,
	};
	CATALOG.get_with((scope, id), || {
		Fields::from_roles(roles.iter().map(String::as_str)).into()
	});
}

static CATALOG: LazyLock<CatalogCache> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(32 * 1024 * 1024)
		.weigher(|_: &(Scope, i64), value: &Cached| {
			value
				.fields
				.weight()
				.saturating_add(size_of::<(Scope, i64, Duration)>() as u32)
		})
		.expire_after(Expiry)
		.build()
});

static ABSENT: LazyLock<Cache<(Scope, i64), ()>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(4096)
		.time_to_live(Duration::from_secs(15))
		.build()
});

fn retain_missing<'a>(key: &mut (Scope, i64), ids: &'a mut [i64]) -> &'a mut [i64] {
	let mut len = 0;
	for i in 0..ids.len() {
		key.1 = ids[i];
		if !CATALOG.contains_key(key) && !ABSENT.contains_key(key) {
			ids[len] = ids[i];
			len += 1;
		}
	}
	&mut ids[..len]
}

async fn restore(db: &crate::db::DbManager, scope: &Scope, ids: &[i64]) -> usize {
	let saved = db
		.load_catalog(scope.account, &scope.country, scope.kind, ids, cache_ttl())
		.await;
	let count = saved.len();
	for (id, metadata, ttl) in saved {
		CATALOG.get_with((scope.clone(), id), || Cached {
			fields: Fields::new(scope.kind, metadata),
			ttl,
		});
	}
	count
}

async fn dispatch(
	ctx: &SubsonicContext,
	scope: &Scope,
	queue: &batch::Queue,
	ticket: &batch::Ticket,
	preview: Option<&SearchPreview<'_>>,
) {
	tokio::time::sleep(Duration::from_millis(4)).await;
	let Some(ids) = queue.seal(ticket) else {
		return;
	};
	let mut key = (scope.clone(), 0);
	let mut buffer = [0; BATCH_SIZE];
	let pending = &mut buffer[..ids.len()];
	pending.copy_from_slice(&ids);
	let mut pending = retain_missing(&mut key, pending);
	if pending.is_empty() {
		return;
	}
	if let Some(db) = &ctx.db {
		if restore(db, scope, pending).await == pending.len() {
			return;
		}
		if let Some(preview) = preview {
			pending = retain_missing(&mut key, pending);
			if pending.is_empty() {
				return;
			}
			let mut items = preview.matching(scope.kind, pending).await;
			items.retain(|(id, _)| {
				key.1 = *id;
				!CATALOG.contains_key(&key)
			});
			if !items.is_empty() {
				db.save_catalog(scope.account, &scope.country, scope.kind, &items)
					.await;
				for (id, metadata) in items {
					CATALOG.get_with((scope.clone(), id), || {
						Fields::new(scope.kind, metadata).into()
					});
				}
			}
			pending = retain_missing(&mut key, pending);
			if pending.is_empty() {
				return;
			}
		}
	}
	let Ok(_permit) = PERMITS.acquire().await else {
		return;
	};
	let missing = retain_missing(&mut key, pending);
	if !missing.is_empty() {
		fetch(ctx, scope, missing).await;
	}
}

async fn request(
	ctx: &SubsonicContext,
	scope: &Scope,
	page: &[i64],
	preview: Option<&SearchPreview<'_>>,
) {
	let queue = batch::Queue::for_scope(scope);
	let tickets = queue.subscribe(page);
	let queue = &queue;
	stream::iter(tickets)
		.for_each_concurrent(4, |ticket| async move {
			ticket
				.done
				.get_or_init(|| dispatch(ctx, scope, queue, &ticket, preview))
				.await;
		})
		.await;
}

fn fill_list(ctx: &SubsonicContext, scope: &Scope, ids: &[i64]) -> Vec<batch::Ticket> {
	if ids.is_empty() {
		return Vec::new();
	}
	let queue = batch::Queue::for_scope(scope);
	let tickets = queue.subscribe(ids);
	let deadline = Instant::now() + LIST_FILL;
	for ticket in &tickets {
		ticket.schedule(deadline, |ticket| {
			let ctx = ctx.clone();
			let scope = scope.clone();
			let queue = Arc::clone(&queue);
			async move { dispatch(&ctx, &scope, &queue, &ticket, None).await }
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

pub(super) fn prime_album_list(
	ctx: &SubsonicContext,
	ids: impl ExactSizeIterator<Item = i64>,
) -> Option<AlbumListPrefetch> {
	if !(1..=MAX_IDS_PER_KIND).contains(&ids.len()) {
		return None;
	}
	prime_items(ctx, ItemKind::Album, ids)
}

pub(super) fn prime_items(
	ctx: &SubsonicContext,
	kind: ItemKind,
	ids: impl Iterator<Item = i64>,
) -> Option<AlbumListPrefetch> {
	let account = ctx.tidal_api.user_id()?;
	let mut key = (
		Scope {
			account,
			country: ctx.tidal_api.catalog_country(),
			kind,
		},
		0,
	);
	let mut pending = [0; MAX_IDS_PER_KIND];
	let mut len = 0;
	for id in ids {
		key.1 = id;
		if id > 0 && !CATALOG.contains_key(&key) && !ABSENT.contains_key(&key) {
			*pending.get_mut(len)? = id;
			len += 1;
		}
	}
	pending[..len].sort_unstable();
	(len > 0).then(|| AlbumListPrefetch {
		_tickets: fill_list(ctx, &key.0, &pending[..len]),
	})
}

fn catalog_kind(kind: ItemKind) -> Kind {
	match kind {
		ItemKind::Song => Kind::Track,
		ItemKind::Album => Kind::Album,
		ItemKind::Artist => Kind::Artist,
	}
}

async fn fetch(ctx: &SubsonicContext, scope: &Scope, page: &[i64]) {
	let kind = catalog_kind(scope.kind);
	match ctx.tidal_api.catalog_metadata(kind, page).await {
		Ok(mut items) => {
			items.retain(|(id, _)| page.binary_search(id).is_ok());
			if let Some(db) = &ctx.db {
				db.save_catalog(scope.account, &scope.country, scope.kind, &items)
					.await;
			}
			let mut found = [false; BATCH_SIZE];
			for (id, metadata) in items {
				if let Ok(i) = page.binary_search(&id) {
					found[i] = true;
					CATALOG.insert(
						(scope.clone(), id),
						Fields::new(scope.kind, metadata).into(),
					);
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

pub(super) async fn prime_album(ctx: &SubsonicContext, album_id: i64) {
	let Some(account) = ctx.tidal_api.user_id() else {
		return;
	};
	let scope = Scope {
		account,
		country: ctx.tidal_api.catalog_country(),
		kind: ItemKind::Album,
	};
	let key = (scope.clone(), album_id);
	if !CATALOG.contains_key(&key) && !ABSENT.contains_key(&key) {
		request(ctx, &scope, &[album_id], None).await;
	}
}

pub(super) async fn prime_songs(ctx: &SubsonicContext, ids: impl Iterator<Item = i64>) {
	let Some(account) = ctx.tidal_api.user_id() else {
		return;
	};
	let scope = Scope {
		account,
		country: ctx.tidal_api.catalog_country(),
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
		.for_each_concurrent(2, |page| request(ctx, &scope, page, None))
		.await;
}

pub(super) async fn load(
	ctx: &SubsonicContext,
	ids: &Ids,
	mode: Request<'_, '_>,
) -> HashMap<Key, Fields> {
	let mut result = HashMap::new();
	if !ids.needs_catalog.contains(&true) {
		return result;
	}
	let Some(account) = ctx.tidal_api.user_id() else {
		return result;
	};
	let country = ctx.tidal_api.catalog_country();
	let lookups: usize = KINDS.iter().map(|&kind| ids.catalog(kind).len()).sum();
	result.reserve(lookups);
	let mut missing = KINDS.map(|kind| {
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
			if let Some(Cached { fields, .. }) = CATALOG.get(&lookup) {
				result.insert((kind, id), fields);
			} else if !ABSENT.contains_key(&lookup) {
				pending.push(id);
			}
		}
		(scope, pending)
	});

	let hits = result.len();
	ctx.tidal_api.observe_catalog_cache(
		hits as u64,
		(lookups - hits) as u64,
		CATALOG.entry_count(),
	);
	if hits == lookups {
		return result;
	}
	for (scope, pending) in &mut missing {
		if (pending.len() > MAX_IDS_PER_KIND || matches!(mode, Request::Playlist))
			&& let Some(db) = &ctx.db
		{
			for chunk in pending.chunks(1_000) {
				restore(db, scope, chunk).await;
			}
			let mut lookup = (scope.clone(), 0);
			pending.retain(|&id| {
				lookup.1 = id;
				if let Some(entry) = CATALOG.get(&lookup) {
					result.insert((scope.kind, id), entry.fields);
					return false;
				}
				!ABSENT.contains_key(&lookup)
			});
		}
	}
	if matches!(mode, Request::Playlist | Request::AlbumList) {
		let playlist = matches!(mode, Request::Playlist);
		let kind = if playlist {
			ItemKind::Song
		} else {
			ItemKind::Album
		};
		let (scope, pending) = &missing[kind as usize];
		if pending.is_empty() {
			return result;
		}
		let tickets = fill_list(ctx, scope, &pending[..pending.len().min(MAX_IDS_PER_KIND)]);
		if !playlist {
			wait_for_list(&tickets).await;
		}
	} else {
		let preview = match mode {
			Request::Search(plan) => Some(plan),
			_ => None,
		};
		let batches = (0..MAX_BATCHES_PER_KIND).flat_map(|page| {
			missing.iter().filter_map(move |(scope, ids)| {
				let tail = ids.get(page * BATCH_SIZE..)?;
				(!tail.is_empty()).then(|| (scope, &tail[..tail.len().min(BATCH_SIZE)]))
			})
		});
		let fetch = stream::iter(batches)
			.for_each_concurrent(8, |(scope, page)| request(ctx, scope, page, preview));
		let _ = timeout(BUDGET, fetch).await;
	}
	for (scope, pending) in missing {
		let mut lookup = (scope, 0);
		for id in pending {
			lookup.1 = id;
			if let Some(Cached { fields, .. }) = CATALOG.get(&lookup) {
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
	async fn embedded_artist_roles_are_scoped_and_preserve_existing_fields() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973123);
		let api = TidalApi::new(Arc::new(session), false);
		let mut scope = Scope {
			account: 973123,
			country: api.catalog_country(),
			kind: ItemKind::Artist,
		};
		remember_artist_roles(&api, 42, &[" Composer ".into(), "Artist".into()]);
		remember_artist_roles(&api, 42, &[]);
		let Some(Cached {
			fields: Fields::Artist(roles),
			..
		}) = CATALOG.get(&(scope.clone(), 42))
		else {
			panic!("missing roles");
		};
		assert_eq!(roles.as_ref(), ["composer", "artist"]);
		scope.account += 1;
		assert!(!CATALOG.contains_key(&(scope, 42)));
	}

	fn context(session: Session) -> SubsonicContext {
		with_database(session, None)
	}

	fn with_database(session: Session, db: Option<crate::db::DbManager>) -> SubsonicContext {
		SubsonicContext::new(crate::api::subsonic::middleware::SubsonicContextInner {
			user: "catalog".into(),
			format: "json",
			tidal_api: TidalApi::new(Arc::new(session), false),
			db: db.map(actix_web::web::Data::new),
			use_playlists: false,
			use_favorites: false,
			use_event_batch: false,
			visibility: Default::default(),
		})
	}

	#[sqlx::test]
	async fn playlists_restore_saved_credits_beyond_the_network_batch_limit(
		pool: sqlx::PgPool,
	) -> Result<(), Box<dyn std::error::Error>> {
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('973199')")
			.execute(&pool)
			.await?;
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973199);
		let ctx = with_database(session, Some(crate::db::DbManager { pool }));
		let kind = ItemKind::Song;
		let country = ctx.tidal_api.catalog_country();
		let mut ids = Ids::default();
		let last = MAX_IDS_PER_KIND as i64 + 1;
		ids.history[kind as usize] = (1..=last).collect();
		ids.needs_catalog[kind as usize] = true;
		let rows = (1..=last)
			.map(|id| {
				(
					id,
					Metadata {
						credits: vec![crate::tidal::api::catalog::Credit {
							name: "Composer".into(),
							role: "Composer".into(),
							artist_id: Some("13".into()),
						}],
						..Default::default()
					},
				)
			})
			.collect::<Vec<_>>();
		ctx.db
			.as_ref()
			.expect("database")
			.save_catalog(973199, &country, kind, &rows)
			.await;
		let fields = load(&ctx, &ids, Request::Playlist).await;
		assert_eq!(fields.len(), rows.len());
		let scope = Scope {
			account: 973199,
			country: country.clone(),
			kind,
		};
		for id in 1..=last {
			CATALOG.invalidate(&(scope.clone(), id));
		}
		let fields = load(&ctx, &ids, Request::Detail).await;
		assert_eq!(fields.len(), rows.len());
		let mut song = super::super::Song::default();
		fields[&(kind, last)].song(&mut song);
		assert_eq!(
			song.display_composer.as_deref().map(String::as_str),
			Some("Composer")
		);
		Ok(())
	}

	#[tokio::test]
	async fn large_playlists_use_ready_fields_without_waiting_for_the_next_batch() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973122);
		let ctx = context(session);
		let scope = Scope {
			account: 973122,
			country: ctx.tidal_api.catalog_country(),
			kind: ItemKind::Song,
		};
		let mut ids = Ids::default();
		ids.history[ItemKind::Song as usize] = vec![11, 12];
		ids.needs_catalog[ItemKind::Song as usize] = true;
		CATALOG.insert((scope.clone(), 11), Fields::Empty.into());
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&[12]);
		let (release, resume) = tokio::sync::oneshot::channel();
		tickets[0].schedule(Instant::now() + LIST_FILL, |_| async move {
			resume.await.expect("resume fill");
			CATALOG.insert((scope, 12), Fields::Empty.into());
		});
		let result = timeout(LIST_WAIT, load(&ctx, &ids, Request::Playlist))
			.await
			.expect("cached fields available before the fill");
		assert!(result.contains_key(&(ItemKind::Song, 11)));
		assert!(!result.contains_key(&(ItemKind::Song, 12)));
		release.send(()).expect("fill still running");
		timeout(Duration::from_secs(1), tickets[0].wait_for_fill())
			.await
			.expect("fill completes");
		assert_eq!(load(&ctx, &ids, Request::Playlist).await.len(), 2);
	}

	#[tokio::test]
	async fn oversized_lists_skip_priming_and_pick_up_concurrent_fills_beyond_the_cap() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973102);
		let ctx = context(session);
		let scope = Scope {
			account: 973102,
			country: ctx.tidal_api.catalog_country(),
			kind: ItemKind::Album,
		};
		let last = MAX_IDS_PER_KIND as i64 + 1;
		let mut page: Vec<_> = (1..=last).rev().collect();
		assert!(prime_album_list(&ctx, page.iter().copied()).is_none());
		page.reverse();
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&page[..MAX_IDS_PER_KIND]);
		assert_eq!(tickets.len(), MAX_BATCHES_PER_KIND);
		for ticket in &tickets[1..] {
			ticket.done.set(()).expect("ready batch");
		}
		tickets[0].schedule(Instant::now() + LIST_FILL, |_| async move {
			CATALOG.insert((scope, last), Fields::Empty.into());
		});
		let mut ids = Ids::default();
		ids.history[ItemKind::Album as usize] = page;
		ids.needs_catalog[ItemKind::Album as usize] = true;
		let result = load(&ctx, &ids, Request::AlbumList).await;
		assert!(result.contains_key(&(ItemKind::Album, last)));
	}

	#[tokio::test]
	async fn album_lists_keep_cached_fields_while_a_shared_fill_outlives_the_wait() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973101);
		let ctx = context(session);
		let scope = Scope {
			account: 973101,
			country: ctx.tidal_api.catalog_country(),
			kind: ItemKind::Album,
		};
		let mut ids = Ids::default();
		ids.history[ItemKind::Album as usize] = vec![11, 12];
		ids.needs_catalog[ItemKind::Album as usize] = true;
		CATALOG.insert((scope.clone(), 11), Fields::Empty.into());
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&[12]);
		let (release, resume) = tokio::sync::oneshot::channel();
		tickets[0].schedule(Instant::now() + LIST_FILL, |_| async move {
			resume.await.expect("resume fill");
			CATALOG.insert((scope, 12), Fields::Empty.into());
		});
		let _prefetch = prime_album_list(&ctx, [11, 12].into_iter());
		let (first, second) = timeout(Duration::from_secs(1), async {
			tokio::join!(
				load(&ctx, &ids, Request::AlbumList),
				load(&ctx, &ids, Request::AlbumList)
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
		assert_eq!(load(&ctx, &ids, Request::AlbumList).await.len(), 2);
	}

	#[tokio::test]
	async fn a_failed_prefetch_is_retried_only_after_the_page_finishes() {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(973103);
		let ctx = context(session);
		let scope = Scope {
			account: 973103,
			country: ctx.tidal_api.catalog_country(),
			kind: ItemKind::Album,
		};
		let queue = batch::Queue::for_scope(&scope);
		let tickets = queue.subscribe(&[13]);
		tickets[0].done.set(()).expect("finished without metadata");
		let prefetch = prime_album_list(&ctx, [13].into_iter());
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
