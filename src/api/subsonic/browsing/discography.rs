use super::{
	Album, SearchResultItems, SubsonicContext, TidalAlbum, TidalArtist, TidalError, mapping,
};
use crate::tidal::api::{ARTIST_ALBUM_COUNT_CACHE, cache_ttl};
use moka::future::Cache;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

fn merge_artist_discography(
	artist_id: i64,
	albums_res: Releases,
	singles_res: Releases,
) -> Vec<TidalAlbum> {
	let albums = albums_res.unwrap_or_else(|error| {
		tracing::warn!(artist_id, %error, "Failed to fetch artist albums");
		Vec::new()
	});
	let singles = singles_res.unwrap_or_else(|error| {
		tracing::warn!(artist_id, %error, "Failed to fetch artist singles");
		Vec::new()
	});
	let mut releases = mapping::dedupe_albums(albums.into_iter().chain(singles));
	releases.sort_unstable_by(|a, b| {
		b.release_date
			.cmp(&a.release_date)
			.then_with(|| a.title.cmp(&b.title))
			.then_with(|| a.id.cmp(&b.id))
	});
	releases
}

type Discography = Arc<[Arc<TidalAlbum>]>;
type Releases = Result<Vec<TidalAlbum>, TidalError>;

#[derive(Eq, Hash, PartialEq)]
struct DiscographyKey {
	account: i64,
	country: Arc<str>,
	artist: i64,
}

struct PartialDiscography(Discography);

static DISCOGRAPHIES: LazyLock<Cache<DiscographyKey, Discography>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(16 * 1024 * 1024)
		.time_to_live(cache_ttl())
		.weigher(|key: &DiscographyKey, albums: &Discography| {
			let bytes = size_of::<DiscographyKey>()
				+ key.country.len()
				+ size_of_val(albums.as_ref())
				+ albums
					.iter()
					.map(|album| album.estimated_bytes())
					.sum::<usize>();
			u32::try_from(bytes).unwrap_or(u32::MAX)
		})
		.build()
});

async fn fetch_release_pages<F, Fut>(mut fetch: F) -> Releases
where
	F: FnMut(u32, u32) -> Fut,
	Fut: Future<Output = Result<SearchResultItems<TidalAlbum>, TidalError>>,
{
	const LIMIT: u32 = 500;
	const MAX_PAGES: usize = 512;
	let mut releases = Vec::<TidalAlbum>::new();
	let mut seen = None;
	let mut total = None;
	for _ in 0..MAX_PAGES {
		let offset = releases.len();
		let page = fetch(LIMIT, offset as u32).await?;
		let received = page.items.len();
		if page.offset.is_some_and(|start| start != offset as i32)
			|| received > LIMIT as usize
			|| page.items.iter().any(|album| album.id <= 0)
		{
			return Err(TidalError::Unexpected("Invalid artist release page".into()));
		}
		if let Some(declared) = page.total_number_of_items {
			let count = usize::try_from(declared)
				.map_err(|_| TidalError::Unexpected("Invalid artist release count".into()))?;
			if total.is_some_and(|n| n != count) || count > LIMIT as usize * MAX_PAGES {
				return Err(TidalError::Unexpected(
					"Invalid artist release count".into(),
				));
			}
			total = Some(count);
		}
		let next = offset + received;
		if total.is_some_and(|count| next > count || (received == 0 && next < count)) {
			return Err(TidalError::Unexpected(
				"Incomplete artist release list".into(),
			));
		}
		if offset == 0 {
			releases = page.items;
			if let Some(count) = total {
				releases.reserve(count.min(10_000).saturating_sub(received));
			}
		} else {
			let ids = seen.get_or_insert_with(|| {
				releases
					.iter()
					.map(|album| album.id)
					.collect::<HashSet<_>>()
			});
			if page.items.iter().any(|album| !ids.insert(album.id)) {
				return Err(TidalError::Unexpected(
					"Overlapping artist release pages".into(),
				));
			}
			releases.extend(page.items);
		}
		let limit = page.limit.filter(|&n| n > 0).map_or(LIMIT, |n| n as u32);
		if total.map_or(received < limit as usize, |n| next == n) {
			return Ok(releases);
		}
	}
	Err(TidalError::Unexpected(
		"Too many artist release pages".into(),
	))
}

async fn cached_discography(
	key: DiscographyKey,
	load: impl Future<Output = (Releases, Releases)>,
) -> Discography {
	let artist_id = key.artist;
	if key.account <= 0 || artist_id <= 0 {
		let (albums, singles) = load.await;
		return merge_artist_discography(artist_id, albums, singles)
			.into_iter()
			.map(Arc::new)
			.collect();
	}
	DISCOGRAPHIES
		.try_get_with(key, async {
			let (albums, singles) = load.await;
			let complete = albums.is_ok() && singles.is_ok();
			let releases = merge_artist_discography(artist_id, albums, singles);
			if !complete {
				return Err(PartialDiscography(
					releases.into_iter().map(Arc::new).collect(),
				));
			}
			ARTIST_ALBUM_COUNT_CACHE.insert(artist_id, releases.len() as i32);
			Ok(releases
				.into_iter()
				.map(TidalAlbum::into_cached_arc)
				.collect())
		})
		.await
		.unwrap_or_else(|partial| Arc::clone(&partial.0))
}

pub(super) async fn artist_albums(ctx: &SubsonicContext, artist: &TidalArtist) -> Vec<Album> {
	let api = &ctx.tidal_api;
	let key = DiscographyKey {
		account: api.user_id().unwrap_or_default(),
		country: api.catalog_country(),
		artist: artist.id,
	};
	let releases = cached_discography(key, async {
		tokio::join!(
			fetch_release_pages(|limit, offset| api.get_artist_albums(artist.id, limit, offset)),
			fetch_release_pages(|limit, offset| api.get_artist_singles(artist.id, limit, offset)),
		)
	})
	.await;
	map_releases(ctx, artist, &releases)
}

fn map_releases(
	ctx: &SubsonicContext,
	artist: &TidalArtist,
	releases: &[Arc<TidalAlbum>],
) -> Vec<Album> {
	let albums = releases.iter().map(Arc::as_ref);
	let artists = Some(std::slice::from_ref(artist));
	if ctx.visibility.is_empty() {
		return mapping::map_tidal_albums_ref_batch(albums, ctx, artists);
	}
	mapping::map_tidal_albums_ref_batch(
		albums.filter(|album| ctx.visibility.allows_album(album)),
		ctx,
		artists,
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::api::ALBUM_CACHE;

	fn release(id: i64, title: &str, date: &str) -> TidalAlbum {
		TidalAlbum {
			id,
			title: title.into(),
			release_date: Some(date.into()),
			..Default::default()
		}
	}

	fn scope(account: i64, country: &str, artist: i64) -> DiscographyKey {
		DiscographyKey {
			account,
			country: country.into(),
			artist,
		}
	}

	#[tokio::test]
	async fn discography_coalesces_both_feeds_and_shares_ordered_albums() {
		let calls = std::cell::Cell::new(0);
		let load = || async {
			calls.set(calls.get() + 1);
			tokio::task::yield_now().await;
			let older = release(981002, "Archive", "2009-01-01");
			let mut lp = release(981003, "New", "2025-01-01");
			lp.audio_quality = Some("HIGH".into());
			let mut hifi = release(981004, "New", "2025-01-01");
			hifi.audio_quality = Some("LOSSLESS".into());
			(
				Ok(vec![older, lp]),
				Ok(vec![hifi, release(981005, "Extra", "2025-01-01")]),
			)
		};
		let get = || cached_discography(scope(1, "US", 981001), load());
		let (first, concurrent) = tokio::join!(get(), get());
		let repeat = get().await;
		assert_eq!(calls.get(), 1);
		assert!(Arc::ptr_eq(&first, &concurrent));
		assert!(Arc::ptr_eq(&repeat, &first));
		assert_eq!(
			first.iter().map(|album| album.id).collect::<Vec<_>>(),
			[981005, 981004, 981002]
		);
		assert_eq!(ARTIST_ALBUM_COUNT_CACHE.get(&981001), Some(3));
		for album in first.iter() {
			assert!(Arc::ptr_eq(
				album,
				&ALBUM_CACHE.get(&album.id).expect("shared album")
			));
		}
	}

	#[tokio::test]
	async fn discography_retries_incomplete_feeds_and_skips_anonymous_sessions() {
		let partial = cached_discography(scope(1, "US", 981010), async {
			(
				Ok(vec![release(981011, "Partial", "2020")]),
				Err(TidalError::RateLimit),
			)
		})
		.await;
		assert_eq!(partial.len(), 1);
		assert!(!ALBUM_CACHE.contains_key(&981011));
		assert!(!ARTIST_ALBUM_COUNT_CACHE.contains_key(&981010));
		let failed = cached_discography(scope(1, "US", 981010), async {
			(Err(TidalError::RateLimit), Err(TidalError::RateLimit))
		})
		.await;
		assert!(failed.is_empty());
		for (account, country, artist, title) in [
			(1, "US", 981010, "Recovered"),
			(1, "GB", 981010, "UK"),
			(2, "GB", 981010, "Other account"),
			(2, "GB", 981012, "Other artist"),
			(0, "GB", 981010, "Anonymous"),
			(0, "GB", 981010, "Anonymous retry"),
		] {
			let id = if account > 0 { 981013 } else { 981014 };
			let result = cached_discography(scope(account, country, artist), async {
				(Ok(vec![release(id, title, "2025")]), Ok(vec![]))
			})
			.await;
			assert_eq!(result[0].title, title);
		}
		assert!(!ALBUM_CACHE.contains_key(&981014));
	}

	#[tokio::test]
	async fn discography_rejects_missing_or_inconsistent_pages() {
		for (second, missing) in [
			(Some(4), false),
			(Some(1), false),
			(Some(2), true),
			(None, true),
		] {
			let result = fetch_release_pages(|_, offset| async move {
				Ok(SearchResultItems {
					offset: Some(offset as i32),
					limit: Some(1),
					total_number_of_items: if offset == 0 { Some(2) } else { second },
					items: if offset > 0 && missing {
						vec![]
					} else {
						vec![release(1 + offset as i64, "LP", "2025")]
					},
				})
			})
			.await;
			assert!(result.is_err(), "{second:?} missing={missing}");
		}
		let repeated = fetch_release_pages(|_, _| async {
			Ok(SearchResultItems {
				items: vec![release(1, "Repeated", "2018")],
				total_number_of_items: Some(2),
				limit: Some(1),
				offset: None,
			})
		})
		.await;
		assert!(repeated.is_err());
		let releases = fetch_release_pages(|_, offset| async move {
			Ok(SearchResultItems {
				offset: Some(offset as i32),
				limit: Some(1),
				total_number_of_items: (offset == 0).then_some(2),
				items: vec![release(1 + offset as i64, "Example", "2021")],
			})
		})
		.await
		.expect("complete listing");
		assert_eq!(releases.len(), 2);
	}

	#[test]
	fn discography_filters_each_profile_without_mutating_the_cache() {
		use crate::api::subsonic::middleware::SubsonicContextInner;
		use crate::api::subsonic::visibility::VisibilityPolicy;
		use crate::tidal::api::TidalApi;
		use crate::tidal::session::{Session, SessionOptions};

		let artist = TidalArtist {
			id: 981050,
			name: "Example".into(),
			..Default::default()
		};
		let releases = [
			Arc::new(release(981051, "LP", "2024")),
			Arc::new(release(981052, "EP", "2022")),
		];
		let map = |visibility| {
			let ctx = SubsonicContext::new(SubsonicContextInner {
				db: None,
				user: "test-profile".into(),
				format: "json",
				tidal_api: TidalApi::new(
					Arc::new(Session::new(SessionOptions::default(), None)),
					false,
				),
				use_playlists: false,
				use_favorites: false,
				use_event_batch: false,
				visibility,
			});
			map_releases(&ctx, &artist, &releases)
		};
		let visible = map(VisibilityPolicy::new([], [981051], []));
		assert_eq!(visible.len(), 1);
		assert_eq!(visible[0].id, "981052");
		assert_eq!(visible[0].artist, "Example");
		let full = map(VisibilityPolicy::default());
		assert_eq!(full.len(), 2);
		assert_eq!(full[0].id, "981051");
	}

	#[test]
	fn test_merge_artist_discography_keeps_successful_side() {
		let album = TidalAlbum {
			id: 10,
			title: "LP".to_string(),
			..Default::default()
		};
		let single = TidalAlbum {
			id: 20,
			title: "Single".to_string(),
			..Default::default()
		};

		let only_albums = merge_artist_discography(
			1,
			Ok(vec![album]),
			Err(TidalError::Unexpected("singles unavailable".to_string())),
		);
		assert_eq!(only_albums.len(), 1);
		assert_eq!(only_albums[0].id, 10);

		let only_singles = merge_artist_discography(
			1,
			Err(TidalError::Unexpected("albums unavailable".to_string())),
			Ok(vec![single]),
		);
		assert_eq!(only_singles.len(), 1);
		assert_eq!(only_singles[0].id, 20);
	}
}
