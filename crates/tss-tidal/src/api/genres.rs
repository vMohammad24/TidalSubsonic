use super::{ConfigurableTtlExpiry, TidalApi, clamp_weight};
use crate::error::TidalError;
use crate::models::{Album, SearchResultItems, Track};
use moka::{Equivalent, future::Cache, sync::Cache as SyncCache};
use serde::de::DeserializeOwned;
use std::sync::{Arc, LazyLock};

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

pub(super) trait GenreItem: DeserializeOwned + Send + Sync + 'static {
	const SUFFIX: &'static str;
	const METRIC: &'static str;
	fn id(&self) -> i64;
	fn share(self) -> Arc<Self>;
}

impl GenreItem for Track {
	const SUFFIX: &'static str = "/tracks";
	const METRIC: &'static str = "genre_tracks";
	fn id(&self) -> i64 {
		self.id
	}
	fn share(self) -> Arc<Self> {
		self.into_cached_arc()
	}
}

impl GenreItem for Album {
	const SUFFIX: &'static str = "/albums";
	const METRIC: &'static str = "genre_albums";
	fn id(&self) -> i64 {
		self.id
	}
	fn share(self) -> Arc<Self> {
		self.into_cached_arc()
	}
}

impl TidalApi {
	pub async fn get_genre_tracks_arc(
		&self,
		path: &str,
		limit: u32,
		offset: u32,
	) -> Result<GenrePage<Track>, TidalError> {
		self.genre_page(&TRACKS, path, limit, offset).await
	}

	pub async fn get_genre_albums_arc(
		&self,
		path: &str,
		limit: u32,
		offset: u32,
	) -> Result<GenrePage<Album>, TidalError> {
		self.genre_page(&ALBUMS, path, limit, offset).await
	}

	async fn genre_page<T: GenreItem>(
		&self,
		cache: &Pages<T>,
		path: &str,
		limit: u32,
		offset: u32,
	) -> Result<GenrePage<T>, TidalError> {
		let Some(account) = self.user_id().filter(|&id| id > 0 && limit > 0) else {
			return self.fetch_genre_page(path, limit, offset, Arc::new).await;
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
			.or_try_insert_with(self.fetch_genre_page(path, limit, offset, T::share))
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
	) -> Result<GenrePage<T>, TidalError> {
		let page = self.get_genre_items::<T>(path, limit, offset).await?;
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
	use crate::models::Category;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::atomic::{AtomicUsize, Ordering};

	fn scoped(server: &MockServer, country: &str, account: i64) -> TidalApi {
		let mut api = browsing_api(server, country);
		Arc::get_mut(&mut api.session)
			.expect("unshared session")
			.user_id = Some(account);
		api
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
