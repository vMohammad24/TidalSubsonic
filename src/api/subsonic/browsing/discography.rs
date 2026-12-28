use super::{Album, SubsonicContext, TidalAlbum, TidalArtist, TidalError, mapping};
use crate::tidal::api::{ARTIST_ALBUM_COUNT_CACHE, cache_ttl};
use moka::future::Cache;
use std::sync::{Arc, LazyLock};

fn ordered_releases(albums: Vec<TidalAlbum>) -> Vec<TidalAlbum> {
	let mut releases = mapping::dedupe_albums(albums);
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

async fn cached_discography(
	key: DiscographyKey,
	load: impl Future<Output = Releases>,
) -> Discography {
	let artist_id = key.artist;
	let cacheable = key.account > 0 && artist_id > 0;
	let fetch = async {
		let albums = ordered_releases(load.await?);
		if !cacheable {
			return Ok::<Discography, TidalError>(albums.into_iter().map(Arc::new).collect());
		}
		ARTIST_ALBUM_COUNT_CACHE.insert(artist_id, albums.len() as i32);
		Ok(albums
			.into_iter()
			.map(TidalAlbum::into_cached_arc)
			.collect())
	};
	let result = if cacheable {
		DISCOGRAPHIES.try_get_with(key, fetch).await
	} else {
		fetch.await.map_err(Arc::new)
	};
	result.unwrap_or_else(|error| {
		tracing::warn!(artist_id, %error, "Failed to fetch artist releases");
		Arc::default()
	})
}

pub(super) async fn releases(ctx: &SubsonicContext, artist: i64) -> Discography {
	let api = &ctx.tidal_api;
	let key = DiscographyKey {
		account: api.user_id().unwrap_or_default(),
		country: api.catalog_country(),
		artist,
	};
	cached_discography(key, api.get_all_artist_releases(artist)).await
}

pub(super) fn map_releases(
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
	async fn discography_coalesces_listings_and_shares_ordered_albums() {
		let calls = std::cell::Cell::new(0);
		let load = || async {
			calls.set(calls.get() + 1);
			tokio::task::yield_now().await;
			let older = release(981002, "Archive", "2009-01-01");
			let mut lp = release(981003, "New", "2025-01-01");
			lp.audio_quality = Some("HIGH".into());
			let mut hifi = release(981004, "New", "2025-01-01");
			hifi.audio_quality = Some("LOSSLESS".into());
			Ok(vec![
				older,
				lp,
				hifi,
				release(981005, "Extra", "2025-01-01"),
			])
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
		let failed =
			cached_discography(scope(1, "US", 981010), async { Err(TidalError::RateLimit) }).await;
		assert!(failed.is_empty());
		assert!(!ARTIST_ALBUM_COUNT_CACHE.contains_key(&981010));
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
				Ok(vec![release(id, title, "2025")])
			})
			.await;
			assert_eq!(result[0].title, title);
		}
		assert!(!ALBUM_CACHE.contains_key(&981014));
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
}
