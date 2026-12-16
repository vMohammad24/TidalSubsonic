use moka::sync::Cache;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

const INLINE_DATE_CAP: usize = 38;
const MAX_FAVORITE_USERS: u64 = 1_000;

#[derive(Clone, Debug, PartialEq, Eq)]
enum CompactDateInner {
	Inline { len: u8, buf: [u8; INLINE_DATE_CAP] },
	Heap(Box<str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactDate(CompactDateInner);

const _: () = assert!(std::mem::size_of::<CompactDate>() == 40);

impl CompactDate {
	pub(crate) fn from_str_slice(s: &str) -> Self {
		let bytes = s.as_bytes();
		if bytes.len() <= INLINE_DATE_CAP {
			let mut buf = [0u8; INLINE_DATE_CAP];
			buf[..bytes.len()].copy_from_slice(bytes);
			Self(CompactDateInner::Inline {
				len: bytes.len() as u8,
				buf,
			})
		} else {
			Self(CompactDateInner::Heap(s.into()))
		}
	}

	pub(crate) fn from_string(s: String) -> Self {
		let bytes = s.as_bytes();
		if bytes.len() <= INLINE_DATE_CAP {
			let mut buf = [0u8; INLINE_DATE_CAP];
			buf[..bytes.len()].copy_from_slice(bytes);
			Self(CompactDateInner::Inline {
				len: bytes.len() as u8,
				buf,
			})
		} else {
			Self(CompactDateInner::Heap(s.into_boxed_str()))
		}
	}

	pub fn as_str(&self) -> &str {
		match &self.0 {
			CompactDateInner::Inline { len, buf } => {
				let end = usize::from(*len).min(INLINE_DATE_CAP);
				std::str::from_utf8(&buf[..end]).unwrap_or("")
			}
			CompactDateInner::Heap(s) => s,
		}
	}
}

impl AsRef<str> for CompactDate {
	fn as_ref(&self) -> &str {
		self.as_str()
	}
}

type ItemFavorites = Arc<RwLock<HashMap<i64, CompactDate>>>;

pub struct FavoritesReadGuard<'a>(std::sync::RwLockReadGuard<'a, HashMap<i64, CompactDate>>);

impl FavoritesReadGuard<'_> {
	#[inline]
	pub fn get(&self, item_id: i64) -> Option<&str> {
		self.0.get(&item_id).map(CompactDate::as_str)
	}

	#[inline]
	pub fn contains(&self, item_id: i64) -> bool {
		self.0.contains_key(&item_id)
	}

	#[inline]
	pub fn len(&self) -> usize {
		self.0.len()
	}

	#[inline]
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}

#[derive(Clone)]
pub struct FavoritesHandle(ItemFavorites);

impl FavoritesHandle {
	#[inline]
	pub fn read(&self) -> Option<FavoritesReadGuard<'_>> {
		self.0.read().ok().map(FavoritesReadGuard)
	}

	pub fn get_date(&self, item_id: i64) -> Option<String> {
		self.0
			.read()
			.ok()?
			.get(&item_id)
			.map(|date| date.as_str().to_owned())
	}

	pub fn with_date<R>(&self, item_id: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
		let guard = self.0.read().ok()?;
		guard.get(&item_id).map(|date| f(date.as_str()))
	}

	pub fn contains(&self, item_id: i64) -> bool {
		self.0
			.read()
			.ok()
			.is_some_and(|guard| guard.contains_key(&item_id))
	}

	pub fn len(&self) -> usize {
		self.0.read().ok().map_or(0, |guard| guard.len())
	}

	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}
}

pub static FAVORITE_CACHE: LazyLock<Cache<i64, ItemFavorites>> = LazyLock::new(|| {
	Cache::builder()
		.time_to_idle(Duration::from_hours(24))
		.max_capacity(MAX_FAVORITE_USERS)
		.build()
});

pub static LOCAL_FAVORITE_CACHE: LazyLock<Cache<String, ItemFavorites>> = LazyLock::new(|| {
	Cache::builder()
		.time_to_idle(Duration::from_hours(24))
		.max_capacity(MAX_FAVORITE_USERS)
		.build()
});

pub fn get_favorites_handle(user_id: i64) -> Option<FavoritesHandle> {
	FAVORITE_CACHE.get(&user_id).map(FavoritesHandle)
}

pub fn get_local_favorites_handle(username: &str) -> Option<FavoritesHandle> {
	LOCAL_FAVORITE_CACHE.get(username).map(FavoritesHandle)
}

pub fn has_local_favorites(username: &str) -> bool {
	LOCAL_FAVORITE_CACHE.contains_key(username)
}

pub fn with_favorite_date<R>(user_id: i64, item_id: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
	let favs = FAVORITE_CACHE.get(&user_id)?;
	let guard = favs.read().ok()?;
	guard.get(&item_id).map(|date| f(date.as_str()))
}

pub fn with_local_favorite_date<R>(
	username: &str,
	item_id: i64,
	f: impl FnOnce(&str) -> R,
) -> Option<R> {
	let favs = LOCAL_FAVORITE_CACHE.get(username)?;
	let guard = favs.read().ok()?;
	guard.get(&item_id).map(|date| f(date.as_str()))
}

pub fn get_favorite_date(user_id: i64, item_id: i64) -> Option<String> {
	with_favorite_date(user_id, item_id, str::to_owned)
}

pub fn get_local_favorite_date(username: &str, item_id: i64) -> Option<String> {
	with_local_favorite_date(username, item_id, str::to_owned)
}

fn insert_into_cache<K: std::hash::Hash + Eq + Send + Sync + 'static>(
	cache: &Cache<K, ItemFavorites>,
	key: K,
	item_id: i64,
	created: CompactDate,
) {
	let user_favorites = cache.get_with(key, || Arc::new(RwLock::new(HashMap::new())));
	if let Ok(mut guard) = user_favorites.write() {
		guard.insert(item_id, created);
	}
}

fn remove_from_cache<K: std::hash::Hash + Eq + Send + Sync + std::borrow::Borrow<Q> + 'static, Q>(
	cache: &Cache<K, ItemFavorites>,
	key: &Q,
	item_id: i64,
) where
	Q: std::hash::Hash + Eq + ?Sized,
{
	if let Some(user_favorites) = cache.get(key)
		&& let Ok(mut guard) = user_favorites.write()
	{
		guard.remove(&item_id);
	}
}

pub fn add_favorite(user_id: i64, item_id: i64, created: String) {
	let created = CompactDate::from_string(created);
	if let Some(user_favorites) = FAVORITE_CACHE.get(&user_id) {
		if let Ok(mut guard) = user_favorites.write() {
			guard.insert(item_id, created);
		}
		return;
	}
	insert_into_cache(&FAVORITE_CACHE, user_id, item_id, created);
}

pub fn add_local_favorite(username: &str, item_id: i64, created: String) {
	let created = CompactDate::from_string(created);
	if let Some(user_favorites) = LOCAL_FAVORITE_CACHE.get(username) {
		if let Ok(mut guard) = user_favorites.write() {
			guard.insert(item_id, created);
		}
		return;
	}
	insert_into_cache(
		&LOCAL_FAVORITE_CACHE,
		username.to_string(),
		item_id,
		created,
	);
}

pub(crate) fn add_favorite_str(user_id: i64, item_id: i64, created: &str) {
	let created = CompactDate::from_str_slice(created);
	if let Some(user_favorites) = FAVORITE_CACHE.get(&user_id) {
		if let Ok(mut guard) = user_favorites.write() {
			guard.insert(item_id, created);
		}
		return;
	}
	insert_into_cache(&FAVORITE_CACHE, user_id, item_id, created);
}

fn to_compact_map(favorites: HashMap<i64, String>) -> HashMap<i64, CompactDate> {
	let mut compact = HashMap::with_capacity(favorites.len());
	for (id, created) in favorites {
		compact.insert(id, CompactDate::from_string(created));
	}
	compact
}

pub fn set_favorites_map(user_id: i64, favorites: HashMap<i64, String>) {
	tracing::debug!(
		"Setting favorites for user_id {}: count {}",
		user_id,
		favorites.len()
	);
	FAVORITE_CACHE.insert(user_id, Arc::new(RwLock::new(to_compact_map(favorites))));
}

pub(crate) fn set_favorites_compact_map(user_id: i64, favorites: HashMap<i64, CompactDate>) {
	tracing::debug!(
		"Setting favorites for user_id {}: count {}",
		user_id,
		favorites.len()
	);
	FAVORITE_CACHE.insert(user_id, Arc::new(RwLock::new(favorites)));
}

pub fn set_local_favorites_map(username: &str, favorites: HashMap<i64, String>) {
	tracing::debug!(
		"Setting local favorites for user {}: count {}",
		username,
		favorites.len()
	);
	LOCAL_FAVORITE_CACHE.insert(
		username.to_string(),
		Arc::new(RwLock::new(to_compact_map(favorites))),
	);
}

pub fn add_local_favorites_str(username: &str, item_ids: &[i64], created: &str) {
	if item_ids.is_empty() {
		return;
	}
	let compact = CompactDate::from_str_slice(created);
	let user_favorites = LOCAL_FAVORITE_CACHE.get(username).unwrap_or_else(|| {
		LOCAL_FAVORITE_CACHE.get_with(username.to_string(), || {
			Arc::new(RwLock::new(HashMap::with_capacity(item_ids.len())))
		})
	});
	if let Ok(mut guard) = user_favorites.write() {
		guard.reserve(item_ids.len());
		for &item_id in item_ids {
			guard.insert(item_id, compact.clone());
		}
	}
}

pub fn remove_local_favorites(username: &str, item_ids: &[i64]) {
	if item_ids.is_empty() {
		return;
	}
	if let Some(user_favorites) = LOCAL_FAVORITE_CACHE.get(username)
		&& let Ok(mut guard) = user_favorites.write()
	{
		for &item_id in item_ids {
			guard.remove(&item_id);
		}
	}
}

pub fn remove_favorite(user_id: i64, item_id: i64) {
	remove_from_cache(&FAVORITE_CACHE, &user_id, item_id);
}

pub fn remove_local_favorite(username: &str, item_id: i64) {
	remove_from_cache(&LOCAL_FAVORITE_CACHE, username, item_id);
}

pub fn get_favorites_count(user_id: i64) -> usize {
	FAVORITE_CACHE
		.get(&user_id)
		.and_then(|favorites| favorites.read().ok().map(|guard| guard.len()))
		.unwrap_or(0)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_user_favorites_cache_operations() {
		let user_id = 998877;
		let item_id = 12345;
		let date = "2023-01-01T00:00:00Z".to_string();

		assert_eq!(get_favorites_count(user_id), 0);
		assert_eq!(get_favorite_date(user_id, item_id), None);

		add_favorite(user_id, item_id, date.clone());
		assert_eq!(get_favorites_count(user_id), 1);
		assert_eq!(get_favorite_date(user_id, item_id), Some(date));

		remove_favorite(user_id, item_id);
		assert_eq!(get_favorites_count(user_id), 0);
		assert_eq!(get_favorite_date(user_id, item_id), None);
	}

	#[test]
	fn test_local_favorites_cache_operations() {
		let username = "test_user_fav";
		let item_id = 54321;
		let date = "2023-06-01T12:00:00Z".to_string();

		assert_eq!(get_local_favorite_date(username, item_id), None);

		add_local_favorite(username, item_id, date.clone());
		assert_eq!(get_local_favorite_date(username, item_id), Some(date));

		remove_local_favorite(username, item_id);
		assert_eq!(get_local_favorite_date(username, item_id), None);
	}

	#[tokio::test]
	async fn test_concurrent_cache_operations() {
		let mut handles = Vec::new();
		for i in 0..20 {
			handles.push(tokio::spawn(async move {
				let user_id = 1000 + i;
				let item_id = 5000 + i;
				let date = format!("2026-01-01T00:00:{:02}Z", i);

				add_favorite(user_id, item_id, date.clone());
				assert_eq!(get_favorite_date(user_id, item_id), Some(date));
				assert!(get_favorites_count(user_id) >= 1);
				remove_favorite(user_id, item_id);
			}));
		}

		for handle in handles {
			handle.await.expect("Task should join successfully");
		}
	}

	#[test]
	fn test_compact_date_inline_and_heap_roundtrip() {
		let short = "2023-01-01T00:00:00Z";
		let tidal = "2024-05-12T18:22:31.123+0000";
		let pg = "2026-12-16T16:40:51.123456+00:00";
		let nanos = "2026-12-16T16:40:51.123456789+00:00";
		let exact_max = "a".repeat(INLINE_DATE_CAP);
		let overflow = "b".repeat(INLINE_DATE_CAP + 1);

		for sample in [short, tidal, pg, nanos, exact_max.as_str()] {
			let cd = CompactDate::from_str_slice(sample);
			assert!(matches!(cd.0, CompactDateInner::Inline { .. }));
			assert_eq!(cd.as_str(), sample);
		}

		let heap_cd = CompactDate::from_string(overflow.clone());
		assert!(matches!(heap_cd.0, CompactDateInner::Heap(_)));
		assert_eq!(heap_cd.as_str(), overflow);
	}

	#[test]
	fn test_favorites_handle_and_zero_copy_lookup() {
		let user_id = 776655;
		let username = "zero_copy_fav_user";
		add_favorite_str(user_id, 10, "2025-01-01T00:00:00Z");
		add_local_favorite(username, 20, "2025-02-02T00:00:00Z".to_string());
		add_local_favorite(username, 21, "2025-03-03T00:00:00Z".to_string());

		let handle = get_favorites_handle(user_id).expect("user favorites handle");
		assert!(handle.contains(10));
		assert_eq!(handle.len(), 1);
		assert_eq!(handle.with_date(10, |d| d.len()), Some(20));
		assert_eq!(
			with_favorite_date(user_id, 10, |d| d.starts_with("2025-01")),
			Some(true)
		);

		let local = get_local_favorites_handle(username).expect("local favorites handle");
		assert!(has_local_favorites(username));
		assert_eq!(local.len(), 2);
		{
			let guard = local.read().expect("read guard");
			assert_eq!(guard.len(), 2);
			assert!(!guard.is_empty());
			assert!(guard.contains(20));
			assert_eq!(guard.get(20), Some("2025-02-02T00:00:00Z"));
			assert_eq!(guard.get(21), Some("2025-03-03T00:00:00Z"));
			assert_eq!(guard.get(99), None);
		}
		assert_eq!(
			with_local_favorite_date(username, 21, str::to_owned),
			Some("2025-03-03T00:00:00Z".to_string())
		);

		add_local_favorites_str(username, &[30, 31], "2025-04-04T00:00:00Z");
		assert_eq!(local.len(), 4);
		remove_local_favorites(username, &[20, 21, 30, 31]);
		assert_eq!(local.len(), 0);

		remove_favorite(user_id, 10);
	}
}
