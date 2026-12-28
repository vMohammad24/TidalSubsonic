use super::{ConfigurableTtlExpiry, TidalApi, clamp_weight};
use crate::error::TidalError;
use crate::models::{Album, Category, SearchResultItems, Track};
use futures_util::FutureExt;
use moka::{Equivalent, future::Cache, sync::Cache as SyncCache};
use std::sync::{Arc, LazyLock};
use tokio::sync::{Notify, OnceCell};

const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Hash, Eq, PartialEq, Clone)]
struct Key<S> {
	account: i64,
	country: Arc<str>,
	path: S,
	limit: u32,
	offset: u32,
}

type PageKey = Key<Arc<str>>;
pub type GenrePage<T> = Arc<SearchResultItems<Arc<T>>>;

impl Equivalent<PageKey> for Key<&str> {
	fn equivalent(&self, other: &PageKey) -> bool {
		self.account == other.account
			&& self.limit == other.limit
			&& self.offset == other.offset
			&& self.country == other.country
			&& self.path == other.path.as_ref()
	}
}

struct Pages<T> {
	pages: Cache<PageKey, GenrePage<T>>,
	first: SyncCache<PageKey, u32>,
}

impl<T: Send + Sync + 'static> Pages<T> {
	fn new(estimated_bytes: fn(&T) -> usize) -> Self {
		let pages = Cache::builder()
			.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
			.weigher(move |key: &PageKey, page: &GenrePage<T>| {
				let bytes = size_of::<PageKey>()
					+ key.country.len()
					+ key.path.len()
					+ size_of_val(page.as_ref())
					+ size_of_val(page.items.as_slice())
					+ page
						.items
						.iter()
						.map(|item| estimated_bytes(item))
						.sum::<usize>();
				clamp_weight(bytes)
			})
			.max_capacity(MAX_BYTES)
			.build();
		let first = SyncCache::builder()
			.expire_after(ConfigurableTtlExpiry { multiplier: 1 })
			.max_capacity(256)
			.build();
		Self { pages, first }
	}

	async fn lookup(&self, key: &Key<&str>) -> Option<GenrePage<T>> {
		if let Some(page) = self.pages.get(key).await {
			return Some(page);
		}
		let mut prefix = Key {
			offset: 0,
			limit: 0,
			..key.clone()
		};
		prefix.limit = self.first.get(&prefix)?;
		let end = key.offset.checked_add(key.limit)?;
		if end > prefix.limit || (key.offset == 0 && key.limit == prefix.limit) {
			return None;
		}
		let page = self.pages.get(&prefix).await?;
		let end = page
			.total_number_of_items
			.and_then(|total| u32::try_from(total).ok())
			.map_or(end, |total| total.min(end));
		let slice = page.items.get(key.offset as usize..end as usize)?;
		Some(Arc::new(SearchResultItems {
			items: slice.to_vec(),
			limit: Some(key.limit as i32),
			offset: Some(key.offset as i32),
			total_number_of_items: page.total_number_of_items,
		}))
	}
}

static TRACKS: LazyLock<Pages<Track>> = LazyLock::new(|| Pages::new(Track::estimated_bytes));
static ALBUMS: LazyLock<Pages<Album>> = LazyLock::new(|| Pages::new(Album::estimated_bytes));

pub(super) trait GenreItem: super::openapi::CatalogEntity + Send + Sync + 'static {
	const SUFFIX: &'static str;
	const METRIC: &'static str;
	fn share(self) -> Arc<Self>;
}

impl GenreItem for Track {
	const SUFFIX: &'static str = "/tracks";
	const METRIC: &'static str = "genre_tracks";
	fn share(self) -> Arc<Self> {
		self.into_cached_arc()
	}
}

impl GenreItem for Album {
	const SUFFIX: &'static str = "/albums";
	const METRIC: &'static str = "genre_albums";
	fn share(self) -> Arc<Self> {
		self.into_cached_arc()
	}
}

fn eq_case_insensitive(a: &str, b: &str) -> bool {
	if a.is_ascii() && b.is_ascii() {
		a.eq_ignore_ascii_case(b)
	} else {
		a.to_lowercase() == b.to_lowercase()
	}
}

fn genre_key(value: &str) -> impl Iterator<Item = char> + '_ {
	value
		.chars()
		.filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_' | '/'))
		.flat_map(char::to_lowercase)
}

pub fn resolve_genre_path<'a>(genre: &'a str, categories: &'a [Category]) -> &'a str {
	let trimmed = genre.trim();
	if trimmed.is_empty() {
		return "";
	}

	let mut alias = None;
	for category in categories {
		let path = category.path.trim();
		if path.is_empty() {
			continue;
		}
		let name = category.name.trim();
		if eq_case_insensitive(name, trimmed) || eq_case_insensitive(path, trimmed) {
			return path;
		}
		if alias.is_none()
			&& (genre_key(name).eq(genre_key(trimmed)) || genre_key(path).eq(genre_key(trimmed)))
		{
			alias = Some(path);
		}
	}
	alias.unwrap_or(trimmed)
}

pub struct NamedGenre<'a> {
	api: &'a TidalApi,
	name: &'a str,
	categories: OnceCell<Arc<[Category]>>,
}

impl NamedGenre<'_> {
	pub async fn categories(&self) -> &[Category] {
		self.categories
			.get_or_init(|| async { self.api.get_categories_arc().await.unwrap_or_default() })
			.await
	}

	pub async fn path(&self) -> &str {
		resolve_genre_path(self.name, self.categories().await)
	}

	pub async fn tracks(&self, limit: u32, offset: u32) -> Result<GenrePage<Track>, TidalError> {
		self.page(&TRACKS, limit, offset).await
	}

	pub async fn albums(&self, limit: u32, offset: u32) -> Result<GenrePage<Album>, TidalError> {
		self.page(&ALBUMS, limit, offset).await
	}

	async fn page<T: GenreItem>(
		&self,
		cache: &Pages<T>,
		limit: u32,
		offset: u32,
	) -> Result<GenrePage<T>, TidalError> {
		if limit > 0
			&& !self.name.is_empty()
			&& self
				.name
				.bytes()
				.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
		{
			let resolve = self.path();
			tokio::pin!(resolve);
			if resolve.as_mut().now_or_never().is_none() {
				let confirmed = Notify::new();
				let candidate =
					self.api
						.genre_page(cache, self.name, limit, offset, confirmed.notified());
				tokio::pin!(candidate);
				tokio::select! {
					biased;
					path = &mut resolve => {
						if path == self.name {
							confirmed.notify_one();
							return candidate.await;
						}
					}
					page = &mut candidate => {
						if resolve.await == self.name {
							return page;
						}
					}
				}
			}
		}
		self.api
			.genre_page(
				cache,
				self.path().await,
				limit,
				offset,
				std::future::ready(()),
			)
			.await
	}
}

impl TidalApi {
	pub fn named_genre<'a>(&'a self, name: &'a str) -> NamedGenre<'a> {
		NamedGenre {
			api: self,
			name: name.trim(),
			categories: OnceCell::new(),
		}
	}

	pub async fn get_genre_tracks_arc(
		&self,
		path: &str,
		limit: u32,
		offset: u32,
	) -> Result<GenrePage<Track>, TidalError> {
		self.genre_page(&TRACKS, path, limit, offset, std::future::ready(()))
			.await
	}

	pub async fn get_genre_albums_arc(
		&self,
		path: &str,
		limit: u32,
		offset: u32,
	) -> Result<GenrePage<Album>, TidalError> {
		self.genre_page(&ALBUMS, path, limit, offset, std::future::ready(()))
			.await
	}

	async fn genre_page<T: GenreItem>(
		&self,
		cache: &Pages<T>,
		path: &str,
		limit: u32,
		offset: u32,
		confirmed: impl Future<Output = ()>,
	) -> Result<GenrePage<T>, TidalError> {
		let Some(account) = self.user_id().filter(|&id| id > 0 && limit > 0) else {
			return self
				.fetch_genre_page(path, limit, offset, Arc::new, confirmed)
				.await;
		};
		let key = Key {
			account,
			country: self.session.country_code_arc(),
			path,
			limit,
			offset,
		};
		let observe = |event| {
			self.session
				.observe_cache_access(T::METRIC, event, cache.pages.entry_count())
		};
		if let Some(page) = cache.lookup(&key).await {
			observe("hit");
			return Ok(page);
		}
		observe("miss");
		let key = PageKey {
			account,
			country: key.country,
			path: path.into(),
			limit,
			offset,
		};
		let entry = cache
			.pages
			.entry(key.clone())
			.or_try_insert_with(self.fetch_genre_page(path, limit, offset, T::share, confirmed))
			.await
			.map_err(TidalError::from_shared)?;
		if entry.is_fresh() {
			if offset == 0 && !entry.value().items.is_empty() {
				cache.first.insert(PageKey { limit: 0, ..key }, limit);
			}
			observe("insert");
		}
		Ok(entry.into_value())
	}

	async fn fetch_genre_page<T: GenreItem>(
		&self,
		path: &str,
		limit: u32,
		offset: u32,
		share: fn(T) -> Arc<T>,
		confirmed: impl Future<Output = ()>,
	) -> Result<GenrePage<T>, TidalError> {
		let page = self.request_genre_items::<T>(path, limit, offset).await?;
		confirmed.await;
		self.remember_genre_total(path, limit, &page).await;
		Ok(Arc::new(SearchResultItems {
			items: page.items.into_iter().map(share).collect(),
			limit: page.limit,
			offset: page.offset,
			total_number_of_items: page.total_number_of_items,
		}))
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::time::Duration;
	use tokio::sync::Barrier;
	use tokio::time::timeout;

	fn scoped(server: &MockServer, country: &str, account: i64) -> TidalApi {
		let mut api = browsing_api(server, country);
		Arc::get_mut(&mut api.session)
			.expect("unshared session")
			.user_id = Some(account);
		api
	}

	#[tokio::test]
	async fn available_counts_run_together_and_skip_absent_types() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let both = Arc::new(Barrier::new(2));
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			let both = Arc::clone(&both);
			async move {
				assert!(req.path.contains("limit=0"));
				both.wait().await;
				let count = if req.path.contains("/tracks?") {
					13
				} else {
					25
				};
				MockResponse::json(
					200,
					format!(r#"{{"items":[],"totalNumberOfItems":{count}}}"#),
				)
			}
		})
		.await;
		let api = scoped(&server, "GENRE_BOTH_COUNTS", 1);
		let category = Category {
			path: "pop".into(),
			has_tracks: Some(true),
			..Category::default()
		};
		let totals = timeout(Duration::from_secs(3), api.get_genre_totals(&category))
			.await
			.expect("counts requested together")
			.expect("counts");
		assert_eq!((totals.songs, totals.albums), (13, 25));
		let absent = Category {
			path: "absent".into(),
			has_tracks: Some(false),
			has_albums: Some(false),
			..Category::default()
		};
		let totals = timeout(Duration::from_secs(3), api.get_genre_totals(&absent))
			.await
			.expect("absent genres skip the network")
			.expect("absent counts");
		assert_eq!((totals.songs, totals.albums), (0, 0));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn named_tracks_resolve_categories_and_fetch_one_shared_page_concurrently() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let both = Arc::new(Barrier::new(2));
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			let both = Arc::clone(&both);
			async move {
				both.wait().await;
				if req.path.starts_with("/genres/Pop/tracks?") {
					assert!(req.path.contains("offset=2"));
					assert!(req.path.contains("limit=2"));
					MockResponse::json(
						200,
						r#"{"offset":2,"totalNumberOfItems":4,"items":[{"id":972061},{"id":972062}]}"#,
					)
				} else {
					assert!(req.path.starts_with("/genres?") || req.path == "/genres");
					MockResponse::json(200, r#"[{"path":"Pop","name":"Popular"}]"#)
				}
			}
		})
		.await;
		let api = scoped(&server, "GENRE_NAMED_TRACKS", 1);
		let a = api.named_genre(" Pop ");
		let b = api.named_genre("Pop");
		let (first, second) = timeout(Duration::from_secs(3), async {
			tokio::try_join!(a.tracks(2, 2), b.tracks(2, 2))
		})
		.await
		.expect("parallel page lookup")
		.expect("shared tracks");
		assert!(Arc::ptr_eq(&first, &second));
		assert_eq!(first.items[0].id, 972061);
		assert_eq!(first.items[1].id, 972062);
		assert_eq!(first.total_number_of_items, Some(4));
		assert_eq!(a.path().await, "Pop");
		assert_eq!(b.categories().await[0].name, "Popular");
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn rejected_genre_candidates_never_publish_entities_pages_or_counts() {
		let candidate = Arc::new(Notify::new());
		let server = MockServer::start(move |req: MockRequest| {
			let candidate = Arc::clone(&candidate);
			async move {
				if req.path.starts_with("/genres/Soul/albums?") {
					candidate.notify_one();
					MockResponse::json(200, r#"{"items":[{"id":972063}],"totalNumberOfItems":42}"#)
				} else if req.path.starts_with("/genres/RnB/albums?") {
					MockResponse::json(200, r#"{"items":[{"id":972064}],"totalNumberOfItems":1}"#)
				} else {
					candidate.notified().await;
					MockResponse::json(200, r#"[{"path":"RnB","name":"Soul"}]"#)
				}
			}
		})
		.await;
		let api = scoped(&server, "GENRE_ALBUM_ALIAS", 1);
		let named = api.named_genre("Soul");
		let albums = timeout(Duration::from_secs(3), named.albums(1, 0))
			.await
			.expect("album lookup")
			.expect("canonical album");
		assert_eq!(named.path().await, "RnB");
		assert_eq!(albums.items[0].id, 972064);
		assert_eq!(albums.total_number_of_items, Some(1));
		assert!(crate::api::ALBUM_CACHE.get(&972063).is_none());
		let key = Key {
			account: 1,
			country: api.session.country_code_arc(),
			path: "Soul",
			limit: 1,
			offset: 0,
		};
		assert!(ALBUMS.lookup(&key).await.is_none());
		assert!(!super::super::GENRE_TOTALS.contains_key(&(
			Some(1),
			key.country,
			"Soul".into(),
			Album::SUFFIX
		)));
	}

	#[tokio::test]
	async fn slash_aliases_use_only_the_resolved_path() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			let index = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				if index == 0 {
					assert!(req.path.starts_with("/genres?") || req.path == "/genres");
					MockResponse::json(200, r#"[{"path":"HipHop","name":"Hip Hop / Rap"}]"#)
				} else {
					assert!(req.path.starts_with("/genres/HipHop/tracks?"));
					MockResponse::json(200, r#"{"items":[{"id":972065}]}"#)
				}
			}
		})
		.await;
		let api = scoped(&server, "GENRE_SLASH_ALIAS", 1);
		let named = api.named_genre("Hip Hop/Rap");
		let tracks = named.tracks(1, 0).await.expect("canonical tracks");
		assert_eq!(named.path().await, "HipHop");
		assert_eq!(tracks.items[0].id, 972065);
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn genre_tracks_share_concurrent_misses_and_covered_ranges() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/genres/R%26B/tracks?"));
				if req.path.contains("offset=4") {
					return MockResponse::json(
						200,
						r#"{"offset":4,"limit":2,"totalNumberOfItems":6,
						"items":[{"id":972005},{"id":972006}]}"#,
					);
				}
				assert!(req.path.contains("limit=4"));
				MockResponse::json(
					200,
					r#"{"offset":0,"limit":4,"totalNumberOfItems":6,
					"items":[{"id":972001},{"id":972002},{"id":972003},{"id":972004}]}"#,
				)
			}
		})
		.await;
		let api = scoped(&server, "GENRE_RANGES", 1);
		let fetch = || api.get_genre_tracks_arc("R&B", 4, 0);
		let (left, right) = tokio::join!(fetch(), fetch());
		let first = left.expect("first page");
		assert!(Arc::ptr_eq(&first, &right.expect("coalesced page")));
		assert!(Arc::ptr_eq(
			&first.items[0],
			&crate::api::TRACK_CACHE.get(&972001).expect("cached track"),
		));
		let subset = api.get_genre_tracks_arc("R&B", 2, 1).await.expect("subset");
		assert_eq!(
			(subset.limit, subset.offset, subset.total_number_of_items),
			(Some(2), Some(1), Some(6))
		);
		assert_eq!(subset.items.len(), 2);
		assert!(Arc::ptr_eq(&first.items[1], &subset.items[0]));
		assert!(Arc::ptr_eq(&first.items[2], &subset.items[1]));
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		let tail = api.get_genre_tracks_arc("R&B", 2, 4).await.expect("tail");
		assert_eq!(tail.items[0].id, 972005);
		let repeated = api
			.get_genre_tracks_arc("R&B", 2, 4)
			.await
			.expect("cached tail");
		assert!(Arc::ptr_eq(&tail, &repeated));
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn genre_pages_and_totals_respect_account_country_path_and_kind() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst) + 1;
			async move {
				MockResponse::json(
					200,
					format!(
						r#"{{"totalNumberOfItems":{n},"items":[{{"id":972010,"title":"{n}"}}]}}"#
					),
				)
			}
		})
		.await;
		let api = scoped(&server, "GENRE_A", 1);
		let other = scoped(&server, "GENRE_A", 2);
		let abroad = scoped(&server, "GENRE_B", 1);
		let anonymous = browsing_api(&server, "GENRE_A");
		for (client, genre, expected) in [
			(&api, "rock", "1"),
			(&other, "rock", "2"),
			(&abroad, "rock", "3"),
			(&api, "pop", "4"),
			(&api, "rock", "1"),
			(&anonymous, "rock", "5"),
			(&anonymous, "rock", "6"),
		] {
			let page = client
				.get_genre_albums_arc(genre, 1, 0)
				.await
				.expect("albums");
			assert_eq!(page.items[0].title, expected);
		}
		let tracks = api
			.get_genre_tracks_arc("rock", 1, 0)
			.await
			.expect("tracks");
		assert_eq!(tracks.items[0].title, "7");
		let category = Category {
			path: "rock".into(),
			has_tracks: Some(false),
			..Default::default()
		};
		let first = api.get_genre_totals(&category).await.expect("first count");
		let second = other
			.get_genre_totals(&category)
			.await
			.expect("second count");
		assert_eq!((first.albums, second.albums), (1, 2));
		assert_eq!(calls.load(Ordering::SeqCst), 7);
	}

	#[tokio::test]
	async fn genre_failures_and_inconsistent_pages_retry_until_valid() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |_: MockRequest| {
			let n = observed.fetch_add(1, Ordering::SeqCst);
			async move {
				match n {
					0 => MockResponse::json(404, "{}"),
					1 => MockResponse::json(200, "{}"),
					2 => MockResponse::json(200, r#"{"items":[{"id":0}]}"#),
					3 => MockResponse::json(200, r#"{"offset":2,"items":[{"id":972020}]}"#),
					4 => MockResponse::json(200, r#"{"totalNumberOfItems":15,"items":[]}"#),
					_ => MockResponse::json(200, r#"{"items":[{"id":972021}]}"#),
				}
			}
		})
		.await;
		let api = scoped(&server, "GENRE_RETRY", 1);
		let fetch = || api.get_genre_albums_arc("pop", 1, 0);
		for _ in 0..5 {
			assert!(fetch().await.is_err());
		}
		let page = fetch().await.expect("recovered");
		assert_eq!(page.items[0].id, 972021);
		assert!(Arc::ptr_eq(&page, &fetch().await.expect("cached")));
		assert_eq!(calls.load(Ordering::SeqCst), 6);
	}
}
