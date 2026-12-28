use crate::db::BlockedEntityKind;
use crate::tidal::models::entities::{Album, Artist, Track};
use moka::sync::Cache;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

static VISIBILITY_POLICY_CACHE: LazyLock<Cache<String, VisibilityPolicy>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(10_000)
		.time_to_live(Duration::from_secs(300))
		.build()
});

pub fn get_cached_visibility_policy(username: &str) -> Option<VisibilityPolicy> {
	VISIBILITY_POLICY_CACHE.get(username)
}

pub fn set_cached_visibility_policy(username: &str, policy: VisibilityPolicy) {
	VISIBILITY_POLICY_CACHE.insert(username.to_string(), policy);
}

pub fn invalidate_visibility_policy(username: &str) {
	VISIBILITY_POLICY_CACHE.invalidate(username);
}

#[derive(Clone, Debug, Default)]
struct VisibilityPolicyInner {
	blocked_artists: HashSet<i64>,
	blocked_albums: HashSet<i64>,
	blocked_tracks: HashSet<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct VisibilityPolicy {
	inner: Option<Arc<VisibilityPolicyInner>>,
}

impl VisibilityPolicy {
	pub(super) fn same_snapshot(&self, other: &Self) -> bool {
		match (&self.inner, &other.inner) {
			(None, None) => true,
			(Some(a), Some(b)) => Arc::ptr_eq(a, b),
			_ => false,
		}
	}

	#[cfg(test)]
	pub fn new(
		blocked_artists: impl IntoIterator<Item = i64>,
		blocked_albums: impl IntoIterator<Item = i64>,
		blocked_tracks: impl IntoIterator<Item = i64>,
	) -> Self {
		let blocked_artists: HashSet<i64> = blocked_artists.into_iter().collect();
		let blocked_albums: HashSet<i64> = blocked_albums.into_iter().collect();
		let blocked_tracks: HashSet<i64> = blocked_tracks.into_iter().collect();
		if blocked_artists.is_empty() && blocked_albums.is_empty() && blocked_tracks.is_empty() {
			Self { inner: None }
		} else {
			Self {
				inner: Some(Arc::new(VisibilityPolicyInner {
					blocked_artists,
					blocked_albums,
					blocked_tracks,
				})),
			}
		}
	}

	#[inline]
	pub fn is_empty(&self) -> bool {
		self.inner.is_none()
	}

	pub(super) fn filters_artists(&self) -> bool {
		self.inner
			.as_ref()
			.is_some_and(|p| !p.blocked_artists.is_empty())
	}

	pub(super) fn filters_albums(&self) -> bool {
		self.inner
			.as_ref()
			.is_some_and(|p| !p.blocked_artists.is_empty() || !p.blocked_albums.is_empty())
	}

	pub(super) fn allows_album_id(&self, id: i64) -> bool {
		self.inner
			.as_ref()
			.is_none_or(|p| !p.blocked_albums.contains(&id))
	}

	pub fn insert(
		&mut self,
		kind: BlockedEntityKind,
		entity_id: &str,
	) -> Result<(), std::num::ParseIntError> {
		let id = entity_id.parse::<i64>()?;
		let inner = Arc::make_mut(
			self.inner
				.get_or_insert_with(|| Arc::new(VisibilityPolicyInner::default())),
		);
		match kind {
			BlockedEntityKind::Artist => inner.blocked_artists.insert(id),
			BlockedEntityKind::Album => inner.blocked_albums.insert(id),
			BlockedEntityKind::Track => inner.blocked_tracks.insert(id),
		};
		Ok(())
	}

	#[inline]
	pub fn allows_artist(&self, artist: &Artist) -> bool {
		self.allows_artist_id(artist.id)
	}

	#[inline]
	pub(super) fn allows_artist_id(&self, id: i64) -> bool {
		self.inner
			.as_ref()
			.is_none_or(|p| !p.blocked_artists.contains(&id))
	}

	#[inline]
	pub fn allows_album(&self, album: &Album) -> bool {
		let Some(inner) = &self.inner else {
			return true;
		};
		if !inner.blocked_albums.is_empty() && inner.blocked_albums.contains(&album.id) {
			return false;
		}
		if inner.blocked_artists.is_empty() {
			return true;
		}
		album
			.artist
			.as_ref()
			.is_none_or(|artist| !inner.blocked_artists.contains(&artist.id))
			&& album.artists.as_deref().is_none_or(|artists| {
				artists
					.iter()
					.all(|artist| !inner.blocked_artists.contains(&artist.id))
			})
	}

	#[inline]
	pub fn allows_track(&self, track: &Track) -> bool {
		let Some(inner) = &self.inner else {
			return true;
		};
		if !inner.blocked_tracks.is_empty() && inner.blocked_tracks.contains(&track.id) {
			return false;
		}
		if !inner.blocked_albums.is_empty() && inner.blocked_albums.contains(&track.album.id) {
			return false;
		}
		if inner.blocked_artists.is_empty() {
			return true;
		}
		!inner.blocked_artists.contains(&track.artist.id)
			&& track
				.artists
				.iter()
				.all(|artist| !inner.blocked_artists.contains(&artist.id))
			&& track
				.album
				.artist
				.as_ref()
				.is_none_or(|artist| !inner.blocked_artists.contains(&artist.id))
			&& track.album.artists.as_deref().is_none_or(|artists| {
				artists
					.iter()
					.all(|artist| !inner.blocked_artists.contains(&artist.id))
			})
	}

	#[inline]
	pub fn allows_track_id(&self, id: i64) -> bool {
		let Some(inner) = &self.inner else {
			return true;
		};
		inner.blocked_tracks.is_empty() || !inner.blocked_tracks.contains(&id)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn track(track_id: i64, album_id: i64, artist_ids: &[i64]) -> Track {
		let artists: Vec<_> = artist_ids
			.iter()
			.map(|id| Artist {
				id: *id,
				..Default::default()
			})
			.collect();
		Track {
			id: track_id,
			artist: artists.first().cloned().unwrap_or_default(),
			artists: artists.clone(),
			album: Album {
				id: album_id,
				artists: Some(artists),
				..Default::default()
			},
			..Default::default()
		}
	}

	#[test]
	fn artist_blocks_all_credited_tracks() {
		let policy = VisibilityPolicy::new([2], [], []);
		assert!(!policy.allows_track(&track(10, 20, &[1, 2])));
	}

	#[test]
	fn album_and_track_blocks_do_not_hide_the_artist() {
		let policy = VisibilityPolicy::new([], [20], [10]);
		let artist = Artist {
			id: 1,
			..Default::default()
		};
		assert!(policy.allows_artist(&artist));
		assert!(!policy.allows_track(&track(10, 20, &[1])));
	}

	#[test]
	fn album_paging_depends_on_album_and_artist_blocks_only() {
		let tracks = VisibilityPolicy::new([], [], [10]);
		assert!(!tracks.filters_albums());
		assert!(!tracks.filters_artists());
		assert!(tracks.allows_album_id(10));
		let albums = VisibilityPolicy::new([], [20], []);
		assert!(albums.filters_albums());
		assert!(!albums.filters_artists());
		assert!(!albums.allows_album_id(20));
		let artists = VisibilityPolicy::new([30], [], []);
		assert!(artists.filters_albums());
		assert!(artists.filters_artists());
		assert!(artists.allows_album_id(30));
	}

	#[test]
	fn is_empty_reflects_blocked_sets() {
		assert!(VisibilityPolicy::default().is_empty());
		assert!(VisibilityPolicy::new([], [], []).is_empty());
		assert!(!VisibilityPolicy::new([1], [], []).is_empty());
		assert!(!VisibilityPolicy::new([], [2], []).is_empty());
		assert!(!VisibilityPolicy::new([], [], [3]).is_empty());
	}

	#[test]
	fn clone_shares_arc_without_copying_sets() {
		let mut policy = VisibilityPolicy::default();
		policy.insert(BlockedEntityKind::Artist, "7").unwrap();
		let cloned = policy.clone();
		assert!(Arc::ptr_eq(
			policy.inner.as_ref().unwrap(),
			cloned.inner.as_ref().unwrap()
		));
	}

	#[test]
	fn visibility_policy_cache_stores_and_invalidates() {
		let user = "cache-test-user";
		invalidate_visibility_policy(user);
		assert!(get_cached_visibility_policy(user).is_none());

		let policy = VisibilityPolicy::new([42], [], []);
		set_cached_visibility_policy(user, policy);
		let cached = get_cached_visibility_policy(user).expect("cached policy");
		assert!(!cached.is_empty());

		invalidate_visibility_policy(user);
		assert!(get_cached_visibility_policy(user).is_none());
	}
}
