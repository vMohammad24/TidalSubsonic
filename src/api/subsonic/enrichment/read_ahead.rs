use super::{Album, SubsonicContext, catalog};
use futures_util::{StreamExt, stream};
use moka::sync::Cache;
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const WINDOW: usize = 6;
const MAX_ALBUMS: usize = 120;
const BURST: Duration = Duration::from_millis(500);
static SLOTS: Semaphore = Semaphore::const_new(2);

struct Page {
	account: i64,
	country: Arc<str>,
	albums: Box<[i64]>,
	progress: Mutex<Progress>,
}

#[derive(Default)]
struct Progress {
	seen: u128,
	first: Option<Instant>,
}

impl Progress {
	fn advance(&mut self, position: usize, count: usize, now: Instant) -> Option<Range<usize>> {
		let previous = self.seen.trailing_ones() as usize;
		if previous < WINDOW && now.duration_since(*self.first.get_or_insert(now)) > BURST {
			return None;
		}
		self.seen |= 1 << position;
		let prefix = self.seen.trailing_ones() as usize;
		if prefix / WINDOW == previous / WINDOW || prefix == count {
			return None;
		}
		let end = (prefix / WINDOW + 1) * WINDOW;
		Some(prefix..count.min(end))
	}
}

static PAGES: LazyLock<Cache<String, Arc<Page>>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(128)
		.time_to_live(Duration::from_secs(30))
		.build()
});

pub(in crate::api::subsonic) fn remember_albums(ctx: &SubsonicContext, albums: &[Album]) {
	if ctx.db.is_none() || !ctx.visibility.is_empty() || albums.len() <= WINDOW {
		return;
	}
	let Some(account) = ctx.tidal_api.user_id() else {
		return;
	};
	let albums = albums
		.iter()
		.take(MAX_ALBUMS)
		.filter_map(|a| a.id.parse::<i64>().ok())
		.collect();
	PAGES.insert(
		ctx.user.clone(),
		Arc::new(Page {
			account,
			country: ctx.tidal_api.catalog_country(),
			albums,
			progress: Mutex::default(),
		}),
	);
}

pub(super) fn observe(ctx: &SubsonicContext, id: i64) {
	let Some(page) = PAGES.get(ctx.user.as_str()) else {
		return;
	};
	if ctx.tidal_api.user_id() != Some(page.account)
		|| ctx.tidal_api.catalog_country() != page.country
	{
		return;
	}
	let Some(index) = page.albums.iter().position(|&album| album == id) else {
		return;
	};
	let Some(range) = page
		.progress
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.advance(index, page.albums.len(), Instant::now())
	else {
		return;
	};
	let Ok(permit) = SLOTS.try_acquire() else {
		return;
	};
	let ctx = ctx.clone();
	tokio::spawn(async move {
		let _permit = permit;
		tokio::time::sleep(Duration::from_millis(12)).await;
		let seen = page.progress.lock().unwrap_or_else(|e| e.into_inner()).seen;
		let pending = range
			.filter(|i| seen & (1 << i) == 0)
			.map(|i| page.albums[i]);
		let work = stream::iter(pending).for_each_concurrent(WINDOW, |id| {
			let ctx = &ctx;
			async move {
				let tracks = async {
					if let Ok(tracks) = ctx.tidal_api.album_tracks_arc(id).await {
						catalog::prime_songs(ctx, tracks.iter().map(|track| track.id)).await;
					}
				};
				tokio::join!(catalog::prime_album(ctx, id), tracks);
			}
		});
		let _ = tokio::time::timeout(Duration::from_secs(2), work).await;
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_burst_of_distinct_albums_advances_one_window_at_a_time() {
		let mut progress = Progress::default();
		let now = Instant::now();
		for i in [3, 4, 2, 0, 0, 1] {
			assert_eq!(progress.advance(i, 14, now), None);
		}
		assert_eq!(progress.advance(5, 14, now), Some(6..12));
		for i in 5..11 {
			assert_eq!(progress.advance(i, 14, now), None);
		}
		assert_eq!(progress.advance(11, 14, now), Some(12..14));
		assert_eq!(progress.advance(12, 14, now), None);
		assert_eq!(progress.advance(13, 14, now), None);
	}

	#[test]
	fn scattered_or_slow_requests_do_not_read_ahead() {
		let mut progress = Progress::default();
		let now = Instant::now();
		for i in [0, 2, 4, 6, 8, 10] {
			assert_eq!(progress.advance(i, 20, now), None);
		}
		for i in [1, 3, 5] {
			assert_eq!(progress.advance(i, 20, now + Duration::from_secs(1)), None);
		}
	}
}
