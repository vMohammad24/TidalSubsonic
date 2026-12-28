use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

use crate::api::subsonic::browsing::MusicFolderFilter;
use crate::api::subsonic::mapping::{
	map_tidal_album_ref_with_starred, map_tidal_artist_ref_with_starred,
	map_tidal_track_ref_with_starred,
};
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{SearchResult2, SearchResult3, SubsonicResponseWrapper};
use crate::api::subsonic::response::SubsonicResponder;
use crate::api::subsonic::visibility::VisibilityPolicy;
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE, TidalApi};
use crate::tidal::error::TidalError;
use crate::tidal::models::{SearchResultItems, SharedSearchResult};
use crate::util::http_client::QsQuery;
use actix_web::Responder;
use serde::Deserialize;

const MIN_SEARCH_PAGE_SIZE: usize = 20;
const MAX_SEARCH_PAGE_SIZE: usize = 500;
const MAX_SEARCH_PAGES: usize = 5;

#[derive(Clone, Copy)]
struct SearchTargets {
	songs: usize,
	albums: usize,
	artists: usize,
}

#[derive(Default)]
struct VisibleSearchResults {
	pages: Vec<Arc<SharedSearchResult>>,
	songs: Vec<(usize, usize)>,
	albums: Vec<(usize, usize)>,
	artists: Vec<(usize, usize)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery {
	#[serde(default)]
	pub music_folder_id: MusicFolderFilter,
	pub query: Option<String>,
	pub artist_count: Option<i32>,
	pub artist_offset: Option<i32>,
	pub album_count: Option<i32>,
	pub album_offset: Option<i32>,
	pub song_count: Option<i32>,
	pub song_offset: Option<i32>,
}

pub async fn search3(
	query: QsQuery<SearchQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	handle_search(query, subsonic_ctx, 3).await
}

pub async fn search2(
	query: QsQuery<SearchQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
) -> impl Responder {
	handle_search(query, subsonic_ctx, 2).await
}

async fn handle_search(
	query: QsQuery<SearchQuery>,
	subsonic_ctx: actix_web::web::ReqData<SubsonicContext>,
	version: u8,
) -> impl Responder {
	if let Some(error) = query.music_folder_id.error() {
		return error.customize();
	}
	let api = &subsonic_ctx.tidal_api;
	let song_limit = query.song_count.unwrap_or(20).clamp(0, 500) as usize;
	let album_limit = query.album_count.unwrap_or(20).clamp(0, 500) as usize;
	let artist_limit = query.artist_count.unwrap_or(20).clamp(0, 500) as usize;

	let song_offset = query.song_offset.unwrap_or(0).max(0) as usize;
	let album_offset = query.album_offset.unwrap_or(0).max(0) as usize;
	let artist_offset = query.artist_offset.unwrap_or(0).max(0) as usize;

	let target = |offset: usize, limit| {
		if limit == 0 {
			0
		} else {
			offset.saturating_add(limit)
		}
	};

	let mut preview = None;
	let (songs, albums, artists): (Vec<_>, Vec<_>, Vec<_>) = if let Some(q) = query
		.query
		.as_deref()
		.filter(|q| !q.trim().is_empty() && q.trim() != "\"\"")
	{
		let targets = SearchTargets {
			songs: target(song_offset, song_limit),
			albums: target(album_offset, album_limit),
			artists: target(artist_offset, artist_limit),
		};
		let mut primary = Box::pin(fetch_visible_search_results(
			api,
			q,
			&subsonic_ctx.visibility,
			targets,
		));
		let result = tokio::select! {
			biased;
			result = &mut primary => result,
			() = async {
				preview = super::enrichment::SearchPreview::new(
					&subsonic_ctx,
					q,
					[targets.songs, targets.albums, targets.artists],
				);
				if let Some(plan) = &preview {
					plan.start().await;
				}
			} => primary.await,
		};
		match result {
			Ok(results) => {
				let starred_lookup = subsonic_ctx.starred_lookup();
				let starred = starred_lookup.read();

				let s = results
					.songs
					.iter()
					.skip(song_offset)
					.take(song_limit)
					.filter_map(|&(page_idx, item_idx)| {
						results.pages[page_idx]
							.tracks
							.as_ref()
							.and_then(|p| p.items.get(item_idx))
					})
					.map(|t| map_tidal_track_ref_with_starred(t, &starred, None, None))
					.collect();

				let b = results
					.albums
					.iter()
					.skip(album_offset)
					.take(album_limit)
					.filter_map(|&(page_idx, item_idx)| {
						results.pages[page_idx]
							.albums
							.as_ref()
							.and_then(|p| p.items.get(item_idx))
					})
					.map(|a| map_tidal_album_ref_with_starred(a, &starred, None))
					.collect();

				let r = results
					.artists
					.iter()
					.skip(artist_offset)
					.take(artist_limit)
					.filter_map(|&(page_idx, item_idx)| {
						results.pages[page_idx]
							.artists
							.as_ref()
							.and_then(|p| p.items.get(item_idx))
					})
					.map(|art| map_tidal_artist_ref_with_starred(art, &starred))
					.collect();

				(s, b, r)
			}
			Err(e) => {
				tracing::error!("Tidal API Error: {:?}", e);
				return SubsonicResponder(SubsonicResponseWrapper::from_upstream_error(&e))
					.customize();
			}
		}
	} else {
		let starred_lookup = subsonic_ctx.starred_lookup();
		let starred = starred_lookup.read();

		let s = paginate_cache(
			&TRACK_CACHE,
			song_offset,
			song_limit,
			|track| subsonic_ctx.visibility.allows_track(track),
			|track| map_tidal_track_ref_with_starred(track, &starred, None, None),
		);

		let b = paginate_cache(
			&ALBUM_CACHE,
			album_offset,
			album_limit,
			|album| subsonic_ctx.visibility.allows_album(album),
			|album| map_tidal_album_ref_with_starred(album, &starred, None),
		);

		let r = paginate_cache(
			&ARTIST_CACHE,
			artist_offset,
			artist_limit,
			|artist| subsonic_ctx.visibility.allows_artist(artist),
			|artist| map_tidal_artist_ref_with_starred(artist, &starred),
		);

		(s, b, r)
	};

	let total_count = songs.len() + albums.len() + artists.len();

	let artist_opt = if artists.is_empty() {
		None
	} else {
		Some(artists)
	};
	let album_opt = if albums.is_empty() {
		None
	} else {
		Some(albums)
	};
	let song_opt = if songs.is_empty() { None } else { Some(songs) };

	let mut resp = SubsonicResponseWrapper::ok();
	if version == 3 {
		resp.response.search_result3 = Some(SearchResult3 {
			artist: artist_opt,
			album: album_opt,
			song: song_opt,
		});
	} else {
		resp.response.search_result2 = Some(SearchResult2 {
			artist: artist_opt,
			album: album_opt,
			song: song_opt,
		});
	}

	resp.enrich_search(&subsonic_ctx, preview.as_ref()).await;
	SubsonicResponder(resp)
		.customize()
		.insert_header(("X-Total-Count", total_count.to_string()))
}

async fn fetch_visible_search_results(
	api: &TidalApi,
	query: &str,
	visibility: &VisibilityPolicy,
	targets: SearchTargets,
) -> Result<VisibleSearchResults, Arc<TidalError>> {
	fetch_visible_search_results_with(
		visibility,
		targets,
		MAX_SEARCH_PAGES,
		|limit, offset| async move {
			api.search_music(
				query,
				limit,
				offset,
				targets.songs != 0,
				targets.albums != 0,
				targets.artists != 0,
			)
			.await
		},
	)
	.await
}

async fn fetch_visible_search_results_with<F, Fut>(
	visibility: &VisibilityPolicy,
	targets: SearchTargets,
	max_pages: usize,
	mut fetch_page: F,
) -> Result<VisibleSearchResults, Arc<TidalError>>
where
	F: FnMut(u32, u32) -> Fut,
	Fut: std::future::Future<Output = Result<Arc<SharedSearchResult>, Arc<TidalError>>>,
{
	let largest_target = targets.songs.max(targets.albums).max(targets.artists);
	if largest_target == 0 || max_pages == 0 {
		return Ok(VisibleSearchResults::default());
	}

	let requested_page_size =
		largest_target.clamp(MIN_SEARCH_PAGE_SIZE, MAX_SEARCH_PAGE_SIZE) as u32;
	let mut raw_offset = 0u32;
	let mut pages_fetched = 0usize;
	let mut results = VisibleSearchResults::default();
	let mut songs_done = targets.songs == 0;
	let mut albums_done = targets.albums == 0;
	let mut artists_done = targets.artists == 0;

	while !(songs_done && albums_done && artists_done) && pages_fetched < max_pages {
		let page = fetch_page(requested_page_size, raw_offset).await?;
		pages_fetched += 1;
		let stride = search_page_stride(&page, requested_page_size);
		let page_idx = results.pages.len();
		songs_done |= collect_visible_page_indices(
			page.tracks.as_ref(),
			page_idx,
			&mut results.songs,
			targets.songs,
			raw_offset,
			stride,
			|track| visibility.allows_track(track),
		);
		albums_done |= collect_visible_page_indices(
			page.albums.as_ref(),
			page_idx,
			&mut results.albums,
			targets.albums,
			raw_offset,
			stride,
			|album| visibility.allows_album(album),
		);
		artists_done |= collect_visible_page_indices(
			page.artists.as_ref(),
			page_idx,
			&mut results.artists,
			targets.artists,
			raw_offset,
			stride,
			|artist| visibility.allows_artist(artist),
		);
		results.pages.push(page);

		if stride == 0 {
			break;
		}
		let Some(next_offset) = raw_offset.checked_add(stride) else {
			break;
		};
		raw_offset = next_offset;
	}

	Ok(results)
}

fn search_page_stride(result: &SharedSearchResult, fallback: u32) -> u32 {
	[
		result.tracks.as_ref().and_then(|result| result.limit),
		result.albums.as_ref().and_then(|result| result.limit),
		result.artists.as_ref().and_then(|result| result.limit),
	]
	.into_iter()
	.flatten()
	.filter_map(|limit| u32::try_from(limit).ok())
	.filter(|limit| *limit > 0)
	.max()
	.unwrap_or(fallback)
}

fn collect_visible_page_indices<T, P>(
	page: Option<&SearchResultItems<T>>,
	page_idx: usize,
	visible: &mut Vec<(usize, usize)>,
	target: usize,
	raw_offset: u32,
	stride: u32,
	predicate: P,
) -> bool
where
	P: Fn(&T) -> bool,
{
	if target == 0 {
		return true;
	}
	let Some(page) = page else {
		return true;
	};
	let item_count = page.items.len();
	let total = page
		.total_number_of_items
		.and_then(|total| usize::try_from(total).ok());
	let remaining = target.saturating_sub(visible.len());
	if remaining > 0 {
		visible.reserve(remaining.min(item_count));
		visible.extend(
			page.items
				.iter()
				.enumerate()
				.filter(|(_, item)| predicate(item))
				.take(remaining)
				.map(|(item_idx, _)| (page_idx, item_idx)),
		);
	}
	visible.len() >= target
		|| total.is_some_and(|total| raw_offset as usize + item_count >= total)
		|| (total.is_none() && item_count < stride as usize)
}

struct CachedEntry<T> {
	id: i64,
	item: Arc<T>,
}

impl<T> PartialEq for CachedEntry<T> {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id
	}
}

impl<T> Eq for CachedEntry<T> {}

impl<T> PartialOrd for CachedEntry<T> {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

impl<T> Ord for CachedEntry<T> {
	fn cmp(&self, other: &Self) -> Ordering {
		self.id.cmp(&other.id)
	}
}

pub(super) fn paginate_cache<T, P, M, R>(
	cache: &moka::sync::Cache<i64, Arc<T>>,
	offset: usize,
	limit: usize,
	predicate: P,
	mapper: M,
) -> Vec<R>
where
	T: Send + Sync + 'static,
	P: Fn(&T) -> bool,
	M: Fn(&T) -> R,
{
	let target = offset.saturating_add(limit);
	if limit == 0 || target == 0 {
		return Vec::new();
	}

	let mut heap: BinaryHeap<CachedEntry<T>> = BinaryHeap::with_capacity(target.min(1024));
	for (id_arc, item) in cache.iter() {
		let id = *id_arc;
		if heap.len() == target
			&& let Some(top) = heap.peek()
			&& id >= top.id
		{
			continue;
		}
		if !predicate(&item) {
			continue;
		}
		if heap.len() < target {
			heap.push(CachedEntry { id, item });
		} else if let Some(mut top) = heap.peek_mut()
			&& id < top.id
		{
			*top = CachedEntry { id, item };
		}
	}

	heap.into_sorted_vec()
		.into_iter()
		.skip(offset)
		.take(limit)
		.map(|entry| mapper(&entry.item))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tidal::models::entities::Artist;

	#[test]
	fn filtered_search_pages_do_not_overlap() {
		let mut visible = Vec::new();
		let first_page = SearchResultItems {
			items: (0..20).collect(),
			limit: Some(20),
			offset: Some(0),
			total_number_of_items: Some(40),
		};
		let second_page = SearchResultItems {
			items: (20..40).collect(),
			limit: Some(20),
			offset: Some(20),
			total_number_of_items: Some(40),
		};
		assert!(!collect_visible_page_indices(
			Some(&first_page),
			0,
			&mut visible,
			20,
			0,
			20,
			|id| id % 7 != 0,
		));
		assert!(collect_visible_page_indices(
			Some(&second_page),
			1,
			&mut visible,
			20,
			20,
			20,
			|id| id % 7 != 0,
		));
		let pages = [&first_page, &second_page];
		let resolved: Vec<i32> = visible.iter().map(|&(p, i)| pages[p].items[i]).collect();
		let first: Vec<_> = resolved.iter().take(10).copied().collect();
		let second: Vec<_> = resolved.iter().skip(10).take(10).copied().collect();
		assert_eq!(first.len(), 10);
		assert_eq!(second.len(), 10);
		assert!(first.iter().all(|id| !second.contains(id)));
	}

	#[test]
	fn test_paginate_cache_bounded_heap_ordering_and_filtering() {
		let cache: moka::sync::Cache<i64, Arc<i64>> = moka::sync::Cache::new(100);
		for id in [40, 10, 30, 5, 20, 15, 25, 35] {
			cache.insert(id, Arc::new(id * 10));
		}
		cache.run_pending_tasks();

		let page = paginate_cache(&cache, 1, 3, |v| *v % 100 != 0, |v| *v);
		assert_eq!(page, vec![150, 250, 350]);

		let all = paginate_cache(&cache, 0, 20, |_| true, |v| *v);
		assert_eq!(all, vec![50, 100, 150, 200, 250, 300, 350, 400]);

		let empty = paginate_cache(&cache, 0, 0, |_| true, |v| *v);
		assert!(empty.is_empty());
	}

	#[tokio::test]
	async fn test_search_pagination_stops_at_max_pages() {
		let mut visibility = VisibilityPolicy::default();
		visibility
			.insert(crate::db::BlockedEntityKind::Artist, "999")
			.unwrap();

		let fetch_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let counter = fetch_count.clone();

		let results = fetch_visible_search_results_with(
			&visibility,
			SearchTargets {
				songs: 20,
				albums: 20,
				artists: 20,
			},
			MAX_SEARCH_PAGES,
			move |limit, offset| {
				let counter = counter.clone();
				async move {
					counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
					let artists = (0..limit)
						.map(|_| Artist {
							id: 999,
							name: "Blocked Artist".to_string(),
							..Default::default()
						})
						.collect();
					Ok(crate::tidal::models::SearchResult {
						artists: Some(SearchResultItems {
							items: artists,
							limit: Some(limit as i32),
							offset: Some(offset as i32),
							total_number_of_items: Some(10_000),
						}),
						albums: Some(SearchResultItems {
							items: Vec::new(),
							limit: Some(limit as i32),
							offset: Some(offset as i32),
							total_number_of_items: Some(0),
						}),
						tracks: Some(SearchResultItems {
							items: Vec::new(),
							limit: Some(limit as i32),
							offset: Some(offset as i32),
							total_number_of_items: Some(0),
						}),
						playlists: None,
						videos: None,
					}
					.into_cached_arc())
				}
			},
		)
		.await
		.unwrap();

		assert_eq!(
			fetch_count.load(std::sync::atomic::Ordering::SeqCst),
			MAX_SEARCH_PAGES
		);
		assert!(results.artists.is_empty());
	}

	#[test]
	fn test_search_query_deserializes_with_serde_qs() {
		let q: SearchQuery = serde_qs::from_str(
			"query=Daft+Punk&artistCount=5&artistOffset=1&albumCount=10&albumOffset=2&songCount=25&songOffset=3&u=alice",
		)
		.unwrap();
		assert_eq!(q.query.as_deref(), Some("Daft Punk"));
		assert_eq!(q.artist_count, Some(5));
		assert_eq!(q.artist_offset, Some(1));
		assert_eq!(q.album_count, Some(10));
		assert_eq!(q.album_offset, Some(2));
		assert_eq!(q.song_count, Some(25));
		assert_eq!(q.song_offset, Some(3));

		let empty: SearchQuery = serde_qs::from_str("query=&u=alice").unwrap();
		assert_eq!(empty.query.as_deref(), Some(""));

		let quoted_empty: SearchQuery = serde_qs::from_str("query=%22%22&u=alice").unwrap();
		assert_eq!(quoted_empty.query.as_deref(), Some("\"\""));
	}
}
