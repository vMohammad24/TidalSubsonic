use super::{PRELOAD_CACHE_MAX_ENTRIES, SyncCache, TidalApi};
use crate::error::TidalError;
use crate::favorites::{CompactDate, FAVORITE_CACHE, set_favorites_compact_map};
use crate::models::{Album, Artist, FavoriteItem, Track};
use crate::session::Session;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};
use std::time::Duration;
use tokio::sync::{Notify, OnceCell};
use tokio::time::Instant;

#[derive(Default)]
struct Items<T> {
	value: OnceCell<Result<Vec<FavoriteItem<Arc<T>>>, TidalError>>,
	ready: Notify,
}

const RETRY_DELAY: Duration = Duration::from_secs(15);

type Active = Arc<Mutex<State>>;
type Dates = Weak<RwLock<HashMap<i64, CompactDate>>>;

#[derive(Default)]
struct State {
	current: Weak<Reads>,
	complete: Option<(Arc<str>, Dates)>,
	retry: Option<Instant>,
}

impl State {
	fn retire(&mut self) {
		if self.current.strong_count() > 0 && self.retry.is_none() {
			self.retry = Some(Instant::now() + RETRY_DELAY);
		}
		self.current = Weak::new();
	}
}

static ACTIVE: LazyLock<SyncCache<i64, Active>> =
	LazyLock::new(|| SyncCache::new(PRELOAD_CACHE_MAX_ENTRIES));

struct Reads {
	session: Weak<Session>,
	country: Arc<str>,
	metadata: bool,
	tracks: Items<Track>,
	albums: Items<Album>,
	artists: Items<Artist>,
}

pub struct FavoriteReads {
	api: TidalApi,
	user_id: i64,
	active: Active,
	reads: Arc<Reads>,
}

impl TidalApi {
	pub fn favorites_ready(&self) -> bool {
		let Some(user_id) = self.user_id() else {
			return false;
		};
		let Some(dates) = FAVORITE_CACHE.get(&user_id) else {
			return false;
		};
		let Some(active) = ACTIVE.get(&user_id) else {
			return false;
		};
		let country = self.session.country_code_arc();
		let slot = active.lock().unwrap_or_else(|e| e.into_inner());
		slot.complete.as_ref().is_some_and(|(market, published)| {
			*market == country && published.as_ptr() == Arc::as_ptr(&dates)
		})
	}

	pub(super) fn retry_favorites(&self) -> Option<FavoriteReads> {
		let active = ACTIVE.get(&self.user_id()?)?;
		if self.favorites_ready() {
			return None;
		}
		{
			let mut slot = active.lock().unwrap_or_else(|e| e.into_inner());
			if slot.retry? > Instant::now() || slot.current.strong_count() > 0 {
				return None;
			}
			slot.retry = None;
		}
		self.favorite_reads()
	}

	pub fn pending_favorite_reads(&self) -> Option<FavoriteReads> {
		let user_id = self.user_id()?;
		if self.favorites_ready() {
			return None;
		}
		let active = ACTIVE.get(&user_id)?;
		let reads = active
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.current
			.upgrade()?;
		if reads.session.as_ptr() != Arc::as_ptr(&self.session)
			|| reads.country != self.session.country_code_arc()
		{
			return None;
		}
		Some(FavoriteReads {
			api: self.clone(),
			user_id,
			active,
			reads,
		})
	}

	pub fn favorite_reads(&self) -> Option<FavoriteReads> {
		let user_id = self.user_id()?;
		let active = ACTIVE.get_with(user_id, Arc::default);
		let country = self.session.country_code_arc();
		let metadata = self.track_metadata.is_some();
		let reads = {
			let mut slot = active.lock().unwrap_or_else(|e| e.into_inner());
			if let Some(reads) = slot.current.upgrade()
				&& reads.session.as_ptr() == Arc::as_ptr(&self.session)
				&& reads.country == country
				&& reads.metadata == metadata
			{
				reads
			} else {
				let reads = Arc::new(Reads {
					session: Arc::downgrade(&self.session),
					country,
					metadata,
					tracks: Items::default(),
					albums: Items::default(),
					artists: Items::default(),
				});
				slot.retire();
				slot.current = Arc::downgrade(&reads);
				reads
			}
		};
		Some(FavoriteReads {
			api: self.clone(),
			user_id,
			active,
			reads,
		})
	}
}

pub(super) fn invalidate(user_id: i64) {
	if let Some(active) = ACTIVE.get(&user_id) {
		active.lock().unwrap_or_else(|e| e.into_inner()).retire();
	}
}

async fn read<T>(
	cell: &Items<T>,
	fetch: impl Future<Output = Result<Vec<FavoriteItem<T>>, TidalError>>,
	cache: fn(T) -> Arc<T>,
) -> Result<&[FavoriteItem<Arc<T>>], &TidalError> {
	let result = cell
		.value
		.get_or_init(|| async move {
			let items = fetch.await?;
			Ok(items
				.into_iter()
				.map(|fav| FavoriteItem {
					item: cache(fav.item),
					created: fav.created,
				})
				.collect())
		})
		.await;
	cell.ready.notify_waiters();
	result.as_deref()
}

async fn wait_for<T>(items: &Items<T>, wait: Duration) {
	let notified = items.ready.notified();
	if !items.value.initialized() {
		let _ = tokio::time::timeout(wait, notified).await;
	}
}

async fn dates<'a, T>(
	items: &'a Items<T>,
	ids: &[i64],
	wait: Duration,
	id: impl Fn(&T) -> i64,
) -> HashMap<i64, &'a str> {
	if ids.is_empty() {
		return HashMap::new();
	}
	wait_for(items, wait).await;
	let Some(Ok(favorites)) = items.value.get() else {
		return HashMap::new();
	};
	favorites
		.iter()
		.filter_map(|favorite| {
			let key = id(&favorite.item);
			ids.binary_search(&key)
				.ok()
				.map(|_| (key, favorite.created.as_str()))
		})
		.collect()
}

impl FavoriteReads {
	pub async fn wait_for_albums(&self, wait: Duration) {
		wait_for(&self.reads.albums, wait).await;
	}

	fn matches(&self, slot: &State) -> bool {
		slot.current.as_ptr() == Arc::as_ptr(&self.reads)
			&& self.reads.country == self.api.session.country_code_arc()
			&& ACTIVE
				.get(&self.user_id)
				.is_some_and(|active| Arc::ptr_eq(&active, &self.active))
	}

	pub fn is_current(&self) -> bool {
		let slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
		self.matches(&slot)
	}

	pub async fn pending_dates(
		&self,
		track_ids: &[i64],
		album_ids: &[i64],
		artist_ids: &[i64],
		wait: Duration,
	) -> [HashMap<i64, &str>; 3] {
		let (tracks, albums, artists) = tokio::join!(
			dates(&self.reads.tracks, track_ids, wait, |t| t.id),
			dates(&self.reads.albums, album_ids, wait, |a| a.id),
			dates(&self.reads.artists, artist_ids, wait, |a| a.id),
		);
		if self.is_current() {
			[tracks, albums, artists]
		} else {
			Default::default()
		}
	}

	pub(super) async fn preload(self) -> (Vec<i64>, Vec<i64>, crate::models::MixGains) {
		let (albums_res, tracks_res, artists_res) =
			tokio::join!(self.albums(), self.tracks(), self.artists());

		let retry = [albums_res.err(), tracks_res.err(), artists_res.err()]
			.into_iter()
			.flatten()
			.map(|error| match error {
				TidalError::RateLimitAfter(seconds) => {
					RETRY_DELAY.max(Duration::from_secs(*seconds))
				}
				_ => RETRY_DELAY,
			})
			.max();
		let cap = albums_res.map_or(0, <[_]>::len)
			+ tracks_res.map_or(0, <[_]>::len)
			+ artists_res.map_or(0, <[_]>::len);
		let mut favorites = retry.is_none().then(|| HashMap::with_capacity(cap));
		let mut gains = crate::models::MixGains::new();
		let mut favorite_track_ids: Vec<i64> = Vec::with_capacity(5);
		let mut favorite_artist_ids: Vec<i64> = Vec::with_capacity(20);

		if let (Ok(albums), Some(favorites)) = (albums_res, &mut favorites) {
			for album in albums {
				let id = album.item.id;
				favorites.insert(id, CompactDate::from_str_slice(&album.created));
			}
		}

		if let Ok(tracks) = tracks_res {
			for track in tracks {
				let id = track.item.id;
				if track.item.peak.is_some_and(|v| v > 0.0)
					&& super::TRACK_CACHE.get(&id).is_none_or(|cached| {
						!Arc::ptr_eq(&track.item, &cached) && cached.peak.is_none_or(|v| v <= 0.0)
					}) {
					gains.insert(id, (track.item.replay_gain, track.item.peak));
				}
				if let Some(favorites) = &mut favorites {
					favorites.insert(id, CompactDate::from_str_slice(&track.created));
				}
				if favorite_track_ids.len() < 5 {
					favorite_track_ids.push(id);
				}
			}
		}

		if let Ok(artists) = artists_res {
			for artist in artists {
				let id = artist.item.id;
				if let Some(favorites) = &mut favorites {
					favorites.insert(id, CompactDate::from_str_slice(&artist.created));
				}
				if favorite_artist_ids.len() < 20 {
					favorite_artist_ids.push(id);
				}
			}
		}

		if let Some(favorites) = favorites {
			self.publish(favorites);
		} else if let Some(delay) = retry {
			let mut slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
			if slot.current.as_ptr() == Arc::as_ptr(&self.reads) {
				slot.retry = Instant::now().checked_add(delay);
			}
		}

		(favorite_track_ids, favorite_artist_ids, gains)
	}

	pub async fn tracks(&self) -> Result<&[FavoriteItem<Arc<Track>>], &TidalError> {
		read(
			&self.reads.tracks,
			self.api.get_all_favorite_tracks(),
			Track::into_cached_arc,
		)
		.await
	}

	pub async fn albums(&self) -> Result<&[FavoriteItem<Arc<Album>>], &TidalError> {
		read(
			&self.reads.albums,
			self.api.get_all_favorite_albums(),
			Album::into_cached_arc,
		)
		.await
	}

	pub async fn artists(&self) -> Result<&[FavoriteItem<Arc<Artist>>], &TidalError> {
		read(
			&self.reads.artists,
			self.api.get_all_favorite_artists(),
			Artist::into_cached_arc,
		)
		.await
	}

	pub(super) fn publish(&self, dates: HashMap<i64, CompactDate>) {
		let mut slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
		if self.matches(&slot) {
			set_favorites_compact_map(self.user_id, dates);
			slot.complete = FAVORITE_CACHE
				.get(&self.user_id)
				.map(|map| (Arc::clone(&self.reads.country), Arc::downgrade(&map)));
			slot.retry = None;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::browsing_api;
	use super::*;
	use crate::favorites::get_favorite_date;
	use crate::session::test_http::{MockRequest, MockResponse, MockServer};
	use std::sync::atomic::{AtomicUsize, Ordering};

	fn client(server: &MockServer, user: i64) -> TidalApi {
		let mut api = browsing_api(server, "US");
		Arc::get_mut(&mut api.session)
			.expect("unique session")
			.user_id = Some(user);
		api
	}

	#[tokio::test]
	async fn overlapping_reads_share_each_request_and_release_the_results() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/users/993024/favorites/"));
				MockResponse::json(
					200,
					r#"{"items":[{"item":{"id":993025,"title":"A","name":"B"},
					"created":"2025-12-07T10:12:14Z"}],"totalNumberOfItems":1}"#,
				)
			}
		})
		.await;
		let api = client(&server, 993024);
		let preload = api.favorite_reads().expect("user");
		let request = api.favorite_reads().expect("user");
		let (t1, a1, r1, t2, a2, r2) = tokio::join!(
			preload.tracks(),
			preload.albums(),
			preload.artists(),
			request.tracks(),
			request.albums(),
			request.artists(),
		);
		assert!(std::ptr::eq(
			t1.expect("tracks"),
			t2.expect("shared tracks")
		));
		assert!(std::ptr::eq(
			a1.expect("albums"),
			a2.expect("shared albums")
		));
		assert!(std::ptr::eq(
			r1.expect("artists"),
			r2.expect("shared artists")
		));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
		drop(preload);
		drop(request);
		let fresh = api.favorite_reads().expect("user");
		assert_eq!(
			fresh.tracks().await.expect("fresh")[0].created,
			"2025-12-07T10:12:14Z"
		);
		assert_eq!(calls.load(Ordering::SeqCst), 4);
	}

	#[tokio::test]
	async fn pending_track_dates_follow_an_active_read_without_fetching_other_classes() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let server = MockServer::start(move |req: MockRequest| {
			observed.fetch_add(1, Ordering::SeqCst);
			async move {
				assert!(req.path.starts_with("/users/993041/favorites/tracks?"));
				MockResponse::json(
					200,
					r#"{"items":[
					{"item":{"id":993042,"title":"A"},"created":"2025-12-07T10:12:14Z"},
					{"item":{"id":993043,"title":"B"},"created":"2025-10-07T10:12:14Z"}
				],"totalNumberOfItems":2}"#,
				)
			}
		})
		.await;
		let api = client(&server, 993041);
		assert!(api.pending_favorite_reads().is_none());
		let preload = api.favorite_reads().expect("user");
		let reads = api.pending_favorite_reads().expect("active");
		let (dates, result) = tokio::join!(
			biased;
			reads.pending_dates(&[993042], &[], &[], Duration::from_secs(2)),
			preload.tracks(),
		);
		assert_eq!(result.expect("favorites").len(), 2);
		assert_eq!(dates[0], HashMap::from([(993042, "2025-12-07T10:12:14Z")]));
		assert!(dates[1].is_empty() && dates[2].is_empty());
		let missing = reads.pending_dates(&[], &[42], &[], Duration::ZERO).await;
		assert!(missing.iter().all(HashMap::is_empty));
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		preload.publish(HashMap::default());
		assert!(api.pending_favorite_reads().is_none());
	}

	#[tokio::test]
	async fn separate_accounts_sessions_and_markets_never_share_reads() {
		let server =
			MockServer::start(|_: MockRequest| async { MockResponse::json(500, "") }).await;
		let api = client(&server, 993026);
		let other = client(&server, 993027);
		let user = api.favorite_reads().expect("user");
		let separate = other.favorite_reads().expect("other");
		assert!(!Arc::ptr_eq(&user.reads, &separate.reads));
		api.session.options.write().expect("options").country_code = Some("GB".into());
		let market = api.favorite_reads().expect("same user in another market");
		assert!(!Arc::ptr_eq(&user.reads, &market.reads));
		let second = client(&server, 993026);
		second
			.session
			.options
			.write()
			.expect("options")
			.country_code = Some("GB".into());
		let alternate = second.favorite_reads().expect("new session");
		assert!(!Arc::ptr_eq(&market.reads, &alternate.reads));
	}

	#[tokio::test]
	async fn partial_preload_preserves_dates_and_a_complete_empty_retry_stays_ready() {
		let user = 993061;
		let mut session = Session::new(Default::default(), None);
		session.user_id = Some(user);
		let api = TidalApi::new(Arc::new(session), false);
		crate::favorites::add_favorite(user, 42, "existing".into());
		assert!(!api.favorites_ready());
		let preload = api.favorite_reads().expect("user");
		preload
			.reads
			.tracks
			.value
			.set(Err(TidalError::RateLimitAfter(60)))
			.expect("tracks");
		preload
			.reads
			.albums
			.value
			.set(Ok(vec![FavoriteItem {
				created: "partial".into(),
				item: Arc::new(Album {
					id: 41,
					..Default::default()
				}),
			}]))
			.expect("albums");
		preload
			.reads
			.artists
			.value
			.set(Ok(Vec::new()))
			.expect("artists");
		let start = Instant::now();
		preload.preload().await;
		assert_eq!(get_favorite_date(user, 42).as_deref(), Some("existing"));
		assert_eq!(get_favorite_date(user, 41), None);
		assert!(!api.favorites_ready());
		assert!(api.retry_favorites().is_none());
		{
			let active = ACTIVE.get(&user).expect("state");
			let mut state = active.lock().expect("slot");
			assert!(
				state
					.retry
					.is_some_and(|at| at >= start + Duration::from_secs(60))
			);
			state.retry = Some(Instant::now());
		}
		let retry = api.retry_favorites().expect("eligible");
		assert!(api.retry_favorites().is_none());
		retry
			.reads
			.tracks
			.value
			.set(Ok(Vec::new()))
			.expect("tracks");
		retry
			.reads
			.albums
			.value
			.set(Ok(Vec::new()))
			.expect("albums");
		retry
			.reads
			.artists
			.value
			.set(Ok(Vec::new()))
			.expect("artists");
		retry.preload().await;
		assert!(api.favorites_ready());
		assert_eq!(get_favorite_date(user, 42), None);
		api.preload_if_needed();
		assert!(api.pending_favorite_reads().is_none());
		assert!(!super::super::PRELOAD_CACHE.contains_key(&(user, api.session.country_code_arc())));
		api.session.options.write().expect("options").country_code = Some("GB".into());
		assert!(!api.favorites_ready());
	}

	#[tokio::test]
	async fn a_successful_write_retires_pending_reads_and_prevents_stale_dates()
	-> Result<(), TidalError> {
		let server = MockServer::start(|req: MockRequest| async move {
			assert_eq!(req.method, "DELETE");
			MockResponse::json(204, "")
		})
		.await;
		let user = 993028;
		let api = client(&server, user);
		let preload = api.favorite_reads().expect("user");
		preload
			.reads
			.tracks
			.value
			.set(Ok(vec![FavoriteItem {
				created: "2024".into(),
				item: Arc::new(Track {
					id: 41,
					..Default::default()
				}),
			}]))
			.expect("tracks");
		let pending = preload.pending_dates(&[41], &[], &[], Duration::ZERO).await;
		assert_eq!(pending[0].get(&41), Some(&"2024"));
		assert!(preload.is_current());
		let dates = || HashMap::from([(41, CompactDate::from_str_slice("2024"))]);
		preload.publish(dates());
		assert_eq!(get_favorite_date(user, 41).as_deref(), Some("2024"));
		api.remove_favorite_track(41).await?;
		assert!(!preload.is_current());
		assert!(api.favorites_ready());
		assert!(api.retry_favorites().is_none());
		preload.publish(dates());
		assert_eq!(get_favorite_date(user, 41), None);
		let next = api.favorite_reads().expect("user");
		assert!(!Arc::ptr_eq(&preload.reads, &next.reads));
		Ok(())
	}
}
