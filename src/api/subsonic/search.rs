use crate::api::subsonic::models::{SearchResult2, SearchResult3, SubsonicResponseWrapper};
use crate::api::subsonic::response::SubsonicResponder;
use crate::api::subsonic::visibility::VisibilityPolicy;
use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE, TidalApi};
use crate::tidal::error::TidalError;
use crate::tidal::models::SearchResultItems;
use crate::tidal::models::entities::{Album, Artist, Track};
use crate::util::http_client::QsQuery;
use actix_web::Responder;
use serde::Deserialize;

const MIN_SEARCH_PAGE_SIZE: usize = 50;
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
	songs: Vec<Track>,
	albums: Vec<Album>,
	artists: Vec<Artist>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery {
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
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
) -> impl Responder {
	handle_search(query, subsonic_ctx, 3).await
}

pub async fn search2(
	query: QsQuery<SearchQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
) -> impl Responder {
	handle_search(query, subsonic_ctx, 2).await
}

async fn handle_search(
	query: QsQuery<SearchQuery>,
	subsonic_ctx: actix_web::web::ReqData<crate::api::subsonic::middleware::SubsonicContext>,
	version: u8,
) -> impl Responder {
	let api = &subsonic_ctx.tidal_api;
	let mut resp = SubsonicResponseWrapper::ok();
	let song_limit = query.song_count.unwrap_or(20).clamp(0, 500) as usize;
	let album_limit = query.album_count.unwrap_or(20).clamp(0, 500) as usize;
	let artist_limit = query.artist_count.unwrap_or(20).clamp(0, 500) as usize;

	let song_offset = query.song_offset.unwrap_or(0).max(0) as usize;
	let album_offset = query.album_offset.unwrap_or(0).max(0) as usize;
	let artist_offset = query.artist_offset.unwrap_or(0).max(0) as usize;

	let (songs, albums, artists): (Vec<_>, Vec<_>, Vec<_>) = if let Some(q) = query
		.query
		.as_deref()
		.filter(|q| !q.trim().is_empty() && q.trim() != "\"\"")
	{
		match fetch_visible_search_results(
			api,
			q,
			&subsonic_ctx.visibility,
			SearchTargets {
				songs: song_offset.saturating_add(song_limit),
				albums: album_offset.saturating_add(album_limit),
				artists: artist_offset.saturating_add(artist_limit),
			},
		)
		.await
		{
			Ok(results) => {
				let s = results
					.songs
					.into_iter()
					.skip(song_offset)
					.take(song_limit)
					.map(|t| {
						crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
							&t,
							Some(&subsonic_ctx),
							None,
							None,
						)
					})
					.collect();

				let b = results
					.albums
					.into_iter()
					.skip(album_offset)
					.take(album_limit)
					.map(|a| {
						crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
							&a,
							Some(&subsonic_ctx),
							None,
						)
					})
					.collect();

				let r = results
					.artists
					.into_iter()
					.skip(artist_offset)
					.take(artist_limit)
					.map(|art| {
						crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
							&art,
							Some(&subsonic_ctx),
						)
					})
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
		let s = paginate_cache(
			&TRACK_CACHE,
			song_offset,
			song_limit,
			|track| subsonic_ctx.visibility.allows_track(track),
			|track| {
				crate::api::subsonic::mapping::map_tidal_track_to_subsonic(
					track,
					Some(&subsonic_ctx),
					None,
					None,
				)
			},
		);

		let b = paginate_cache(
			&ALBUM_CACHE,
			album_offset,
			album_limit,
			|album| subsonic_ctx.visibility.allows_album(album),
			|album| {
				crate::api::subsonic::mapping::map_tidal_album_to_subsonic(
					album,
					Some(&subsonic_ctx),
					None,
				)
			},
		);

		let r = paginate_cache(
			&ARTIST_CACHE,
			artist_offset,
			artist_limit,
			|artist| subsonic_ctx.visibility.allows_artist(artist),
			|artist| {
				crate::api::subsonic::mapping::map_tidal_artist_to_subsonic(
					artist,
					Some(&subsonic_ctx),
				)
			},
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

	SubsonicResponder(resp)
		.customize()
		.insert_header(("X-Total-Count", total_count.to_string()))
}

async fn fetch_visible_search_results(
	api: &TidalApi,
	query: &str,
	visibility: &VisibilityPolicy,
	targets: SearchTargets,
) -> Result<VisibleSearchResults, TidalError> {
	fetch_visible_search_results_with(
		visibility,
		targets,
		MAX_SEARCH_PAGES,
		|limit, offset| async move { api.search(query, limit, offset).await },
	)
	.await
}

async fn fetch_visible_search_results_with<F, Fut>(
	visibility: &VisibilityPolicy,
	targets: SearchTargets,
	max_pages: usize,
	mut fetch_page: F,
) -> Result<VisibleSearchResults, TidalError>
where
	F: FnMut(u32, u32) -> Fut,
	Fut: std::future::Future<Output = Result<crate::tidal::models::SearchResult, TidalError>>,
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
		songs_done |= collect_visible_page(
			page.tracks,
			&mut results.songs,
			targets.songs,
			raw_offset,
			stride,
			|track| visibility.allows_track(track),
		);
		albums_done |= collect_visible_page(
			page.albums,
			&mut results.albums,
			targets.albums,
			raw_offset,
			stride,
			|album| visibility.allows_album(album),
		);
		artists_done |= collect_visible_page(
			page.artists,
			&mut results.artists,
			targets.artists,
			raw_offset,
			stride,
			|artist| visibility.allows_artist(artist),
		);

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

fn search_page_stride(result: &crate::tidal::models::SearchResult, fallback: u32) -> u32 {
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

fn collect_visible_page<T, P>(
	page: Option<SearchResultItems<T>>,
	visible: &mut Vec<T>,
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
	visible.extend(
		page.items
			.into_iter()
			.filter(predicate)
			.take(target.saturating_sub(visible.len())),
	);
	visible.len() >= target
		|| total.is_some_and(|total| raw_offset as usize + item_count >= total)
		|| (total.is_none() && item_count < stride as usize)
}

fn paginate_cache<T, P, M, R>(
	cache: &moka::future::Cache<i64, T>,
	offset: usize,
	limit: usize,
	predicate: P,
	mapper: M,
) -> Vec<R>
where
	T: Clone + Send + Sync + 'static,
	P: Fn(&T) -> bool,
	M: Fn(&T) -> R,
{
	if limit == 0 {
		return Vec::new();
	}
	let mut items: Vec<_> = cache.iter().collect();
	items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
	items
		.into_iter()
		.filter(|(_, item)| predicate(item))
		.skip(offset)
		.take(limit)
		.map(|(_, item)| mapper(&item))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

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
		assert!(!collect_visible_page(
			Some(first_page),
			&mut visible,
			20,
			0,
			20,
			|id| id % 7 != 0,
		));
		assert!(collect_visible_page(
			Some(second_page),
			&mut visible,
			20,
			20,
			20,
			|id| id % 7 != 0,
		));
		let first: Vec<_> = visible.iter().take(10).copied().collect();
		let second: Vec<_> = visible.iter().skip(10).take(10).copied().collect();
		assert_eq!(first.len(), 10);
		assert_eq!(second.len(), 10);
		assert!(first.iter().all(|id| !second.contains(id)));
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
					})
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
