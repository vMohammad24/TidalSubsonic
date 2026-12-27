use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::{
	Album, AlbumListQuery, SubsonicContext, TidalAlbum, TidalArtist, Track, VisibilityPolicy,
	album_matches_year_filter, album_primary_artist_name, fetch_ordered_page, mapping,
};
use crate::api::listenbrainz::ListenBrainzAlbum;
use crate::api::subsonic::interaction::resolve_track_artist_name;
use crate::tidal::api::{ALBUM_CACHE, TRACK_CACHE};

#[derive(Clone, Copy, Eq)]
struct Name<'a>(&'a str);

impl Name<'_> {
	fn folded(self) -> impl Iterator<Item = char> {
		self.0.trim().chars().flat_map(char::to_lowercase)
	}
}

impl Hash for Name<'_> {
	fn hash<H: Hasher>(&self, state: &mut H) {
		for c in self.folded() {
			c.hash(state);
		}
		u32::MAX.hash(state);
	}
}

impl PartialEq for Name<'_> {
	fn eq(&self, other: &Self) -> bool {
		self.folded().eq(other.folded())
	}
}

#[derive(Clone, Copy)]
enum Match {
	Missing,
	One(i64),
	Ambiguous,
}

impl Match {
	fn record(&mut self, id: i64) {
		if id <= 0 {
			return;
		}
		match self {
			Self::Missing => *self = Self::One(id),
			Self::One(old) if *old != id => *self = Self::Ambiguous,
			_ => {}
		}
	}

	fn id(self) -> Option<i64> {
		match self {
			Self::One(id) => Some(id),
			_ => None,
		}
	}
}

fn matches_artist(expected: &str, primary: &str, credits: &[TidalArtist]) -> bool {
	let expected = Name(expected);
	if expected == Name(primary) {
		return true;
	}
	let mut names = credits
		.iter()
		.map(|a| a.name.trim())
		.filter(|name| !name.is_empty());
	let Some(first) = names.next() else {
		return false;
	};
	let rest = names.flat_map(|name| [',', ' '].into_iter().chain(Name(name).folded()));
	expected.folded().eq(Name(first).folded().chain(rest))
}

fn matches_song(row: &ListenBrainzAlbum, track: &Track) -> bool {
	(row.album.is_empty() || Name(&row.album) == Name(&track.album.title))
		&& matches_artist(
			&row.artist,
			resolve_track_artist_name(track).unwrap_or_default(),
			&track.artists,
		)
}

fn cached_releases<'a>(
	rows: &'a [ListenBrainzAlbum],
	visibility: &VisibilityPolicy,
	albums: impl Iterator<Item = Arc<TidalAlbum>>,
	tracks: impl Iterator<Item = Arc<Track>>,
) -> Vec<(&'a ListenBrainzAlbum, Option<i64>)> {
	let mut by_album = HashMap::with_capacity(rows.len());
	let mut by_song = HashMap::new();
	let mut hits = vec![(Match::Missing, Match::Missing); rows.len()];
	for (i, row) in rows.iter().enumerate() {
		if !row.album.is_empty() {
			by_album
				.entry(Name(&row.album))
				.or_insert_with(Vec::new)
				.push(i);
		}
		if let Some(title) = row.track.as_deref() {
			by_song.entry(Name(title)).or_insert_with(Vec::new).push(i);
		}
	}
	if !by_album.is_empty() {
		for album in albums {
			let Some(indices) = by_album.get(&Name(&album.title)) else {
				continue;
			};
			for &i in indices {
				if matches_artist(
					&rows[i].artist,
					album_primary_artist_name(&album),
					album.artists.as_deref().unwrap_or_default(),
				) {
					hits[i].0.record(album.id);
				}
			}
		}
	}
	if !by_song.is_empty() {
		for track in tracks {
			let Some(indices) = by_song.get(&Name(&track.title)) else {
				continue;
			};
			if !visibility.allows_track(&track) {
				continue;
			}
			for &i in indices {
				if matches_song(&rows[i], &track) {
					hits[i].1.record(track.album.id);
				}
			}
		}
	}
	rows.iter()
		.zip(hits)
		.map(|(row, (album, song))| {
			let best = match song {
				Match::Missing => album,
				_ => song,
			};
			(row, best.id())
		})
		.collect()
}

async fn resolve(
	ctx: &SubsonicContext,
	row: &ListenBrainzAlbum,
	id: Option<i64>,
) -> Option<Arc<TidalAlbum>> {
	let api = &ctx.tidal_api;
	if let Some(id) = id {
		if !ctx.visibility.allows_album_id(id) {
			return None;
		}
		if let Ok(album) = api.get_album_arc(id).await {
			return Some(album);
		}
	}
	let title = if row.album.is_empty() {
		row.track.as_deref()?
	} else {
		&row.album
	};
	let query = format!("{title} {}", row.artist);
	let search = api.search_shared(&query, 1, 0).await.ok()?;
	if !row.album.is_empty() {
		return search.albums.as_ref()?.items.first().map(Arc::clone);
	}
	let track = search.tracks.as_ref()?.items.first()?;
	if !ctx.visibility.allows_track(track)
		|| track.album.id <= 0
		|| Name(&track.title) != Name(title)
		|| !matches_song(row, track)
	{
		return None;
	}
	api.get_album_arc(track.album.id).await.ok()
}

pub(super) async fn page(
	ctx: &SubsonicContext,
	rows: &[ListenBrainzAlbum],
	query: &AlbumListQuery,
	offset: usize,
	size: usize,
) -> Vec<Album> {
	if offset >= rows.len() || size == 0 {
		return Vec::new();
	}
	let candidates = cached_releases(
		rows,
		&ctx.visibility,
		ALBUM_CACHE.iter().map(|(_, album)| album),
		TRACK_CACHE.iter().map(|(_, track)| track),
	);
	let mut seen = HashSet::with_capacity(rows.len().min(offset.saturating_add(size)));
	let albums = fetch_ordered_page(
		candidates,
		offset,
		size,
		8,
		|(row, id)| resolve(ctx, row, id),
		|album| {
			if !ctx.visibility.allows_album(album) {
				return false;
			}
			if query.r#type == "byYear"
				&& !album_matches_year_filter(
					mapping::extract_year(album.release_date.as_deref()),
					query.from_year,
					query.to_year,
				) {
				return false;
			}
			seen.insert(album.id)
		},
	)
	.await;
	mapping::map_tidal_albums_ref_batch(albums, ctx, None)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::models::entities::Artist;

	fn row(artist: &str, album: &str, track: Option<&str>) -> ListenBrainzAlbum {
		ListenBrainzAlbum {
			artist: artist.into(),
			album: album.into(),
			track: track.map(str::to_owned),
		}
	}

	fn album(id: i64, artist: &str, title: &str) -> TidalAlbum {
		TidalAlbum {
			id,
			title: title.into(),
			artist: Some(Artist {
				name: artist.into(),
				..Default::default()
			}),
			..Default::default()
		}
	}

	fn song(id: i64, artist: &str, title: &str, release: &str) -> Arc<Track> {
		Arc::new(Track {
			id: id + 100,
			title: title.into(),
			artist: Artist {
				name: artist.into(),
				..Default::default()
			},
			album: album(id, artist, release),
			..Default::default()
		})
	}

	#[test]
	fn release_matching_preserves_order_and_requires_a_unique_artist_and_title() {
		let rows = [
			row("A", "Common", None),
			row(" bJÖRK", "homogenic", None),
			row("Unknown", "Common", None),
			row("B", "Common", None),
			row("A", "Expired", None),
		];
		let albums = [
			album(1, "A", "Common"),
			album(2, "B", "Common"),
			album(3, "A", "Common"),
			album(4, "Björk", "Homogenic "),
			album(0, "A", "Expired"),
		];
		let tracks = std::iter::from_fn(|| panic!("album-only pages should skip the track cache"));
		let result = cached_releases(
			&rows,
			&VisibilityPolicy::default(),
			albums.into_iter().map(Arc::new),
			tracks,
		);
		assert_eq!(
			result.iter().map(|(_, id)| *id).collect::<Vec<_>>(),
			[None, Some(4), None, Some(2), None]
		);
	}

	#[test]
	fn collaborations_match_the_complete_credit_in_display_order() {
		let credits = ["First", "Second", "Third"].map(|name| Artist {
			name: name.into(),
			..Default::default()
		});
		assert!(matches_artist("first", "First", &credits));
		assert!(matches_artist("First, Second, THIRD", "First", &credits));
		assert!(!matches_artist("Second", "First", &credits));
		assert!(!matches_artist("First, Third, Second", "First", &credits));
		assert!(!matches_artist("First, Second", "First", &credits));
	}

	#[test]
	fn cached_songs_identify_editions_and_incomplete_listens() {
		let rows = [
			row("A", "Release", Some("Song")),
			row("A", "", Some("Song")),
			row("A", "", Some("Unique")),
			row("A", "Other", Some("Unique")),
			row("A", "", Some("Hidden")),
			row("A", "", Some("Guest")),
		];
		let albums = [album(1, "A", "Release"), album(2, "A", "Release")];
		let tracks = [
			song(2, "a", " Song ", "release"),
			song(3, "A", "Song", "Live"),
			song(4, "A", "Unique", "Single"),
			song(4, "A", "Unique", "Single"),
			song(5, "A", "Hidden", "Bonus"),
			song(6, "B", "Guest", "Single"),
		];
		let result = cached_releases(
			&rows,
			&VisibilityPolicy::new([], [], [105]),
			albums.into_iter().map(Arc::new),
			tracks.into_iter(),
		);
		assert_eq!(
			result.iter().map(|(_, id)| *id).collect::<Vec<_>>(),
			[Some(2), None, Some(4), None, None, None]
		);
	}

	#[tokio::test]
	async fn duplicate_releases_and_hidden_entries_do_not_consume_offsets() {
		let mut seen = HashSet::new();
		let rows = fetch_ordered_page(
			vec![None, Some(1), Some(1), Some(2), Some(3), Some(4)],
			1,
			2,
			8,
			std::future::ready,
			|&id| id != 2 && seen.insert(id),
		)
		.await;
		assert_eq!(rows, [3, 4]);
	}
}
