use crate::db::BlockedEntityKind;
use crate::tidal::models::entities::{Album, Artist, Track};
use moka::sync::Cache;
use std::collections::HashSet;
use std::sync::LazyLock;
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
pub struct VisibilityPolicy {
	blocked_artists: HashSet<i64>,
	blocked_albums: HashSet<i64>,
	blocked_tracks: HashSet<i64>,
}

impl VisibilityPolicy {
	#[cfg(test)]
	pub fn new(
		blocked_artists: impl IntoIterator<Item = i64>,
		blocked_albums: impl IntoIterator<Item = i64>,
		blocked_tracks: impl IntoIterator<Item = i64>,
	) -> Self {
		Self {
			blocked_artists: blocked_artists.into_iter().collect(),
			blocked_albums: blocked_albums.into_iter().collect(),
			blocked_tracks: blocked_tracks.into_iter().collect(),
		}
	}

	pub fn is_empty(&self) -> bool {
		self.blocked_artists.is_empty()
			&& self.blocked_albums.is_empty()
			&& self.blocked_tracks.is_empty()
	}

	pub fn insert(
		&mut self,
		kind: BlockedEntityKind,
		entity_id: &str,
	) -> Result<(), std::num::ParseIntError> {
		let id = entity_id.parse::<i64>()?;
		match kind {
			BlockedEntityKind::Artist => self.blocked_artists.insert(id),
			BlockedEntityKind::Album => self.blocked_albums.insert(id),
			BlockedEntityKind::Track => self.blocked_tracks.insert(id),
		};
		Ok(())
	}

	pub fn allows_artist(&self, artist: &Artist) -> bool {
		!self.blocked_artists.contains(&artist.id)
	}

	pub fn allows_album(&self, album: &Album) -> bool {
		!self.blocked_albums.contains(&album.id)
			&& album
				.artist
				.as_ref()
				.is_none_or(|artist| self.allows_artist(artist))
			&& album
				.artists
				.as_deref()
				.is_none_or(|artists| artists.iter().all(|artist| self.allows_artist(artist)))
	}

	pub fn allows_track(&self, track: &Track) -> bool {
		!self.blocked_tracks.contains(&track.id)
			&& self.allows_album(&track.album)
			&& self.allows_artist(&track.artist)
			&& track
				.artists
				.iter()
				.all(|artist| self.allows_artist(artist))
	}

	pub fn allows_track_id(&self, id: i64) -> bool {
		!self.blocked_tracks.contains(&id)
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
	fn is_empty_reflects_blocked_sets() {
		assert!(VisibilityPolicy::default().is_empty());
		assert!(!VisibilityPolicy::new([1], [], []).is_empty());
		assert!(!VisibilityPolicy::new([], [2], []).is_empty());
		assert!(!VisibilityPolicy::new([], [], [3]).is_empty());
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
