use super::{BATCH_SIZE, BUDGET, ItemKind, Metadata, SubsonicContext, catalog_kind};
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::timeout;

const PREVIEW_WAIT: Duration = Duration::from_millis(800);
static PREVIEWS: Semaphore = Semaphore::const_new(4);

type Entries = Vec<(i64, Metadata)>;
type Results = Arc<Mutex<Entries>>;
type Lookup<'a> = Shared<BoxFuture<'a, Option<Results>>>;

pub(in crate::api::subsonic) struct SearchPreview<'a> {
	target: ItemKind,
	result: Lookup<'a>,
}

fn preview_target(sizes: [usize; 3]) -> Option<ItemKind> {
	match sizes.map(|count| count > 0) {
		[true, false, false] => Some(ItemKind::Song),
		[false, true, false] => Some(ItemKind::Album),
		[false, false, true] => Some(ItemKind::Artist),
		_ => None,
	}
}

impl<'a> SearchPreview<'a> {
	pub(in crate::api::subsonic) fn new(
		ctx: &'a SubsonicContext,
		query: &'a str,
		sizes: [usize; 3],
	) -> Option<Self> {
		if !ctx.visibility.is_empty()
			|| sizes.iter().any(|&n| n > BATCH_SIZE)
			|| (query.len() > 256 && query.chars().nth(256).is_some())
		{
			return None;
		}
		ctx.db.as_ref()?;
		let api = &ctx.tidal_api;
		api.user_id()?;
		let target = preview_target(sizes)?;
		let result = async move {
			let _permit = PREVIEWS.try_acquire().ok()?;
			let mut groups = timeout(
				BUDGET,
				api.search_metadata(query, catalog_kind(target), false),
			)
			.await
			.ok()?
			.ok()?;
			Some(Arc::new(Mutex::new(std::mem::take(
				&mut groups[target as usize],
			))))
		}
		.boxed()
		.shared();
		Some(Self { target, result })
	}

	pub(in crate::api::subsonic) async fn start(&self) {
		let _ = self.result.clone().await;
	}

	pub(super) async fn matching(&self, kind: ItemKind, ids: &[i64]) -> Entries {
		if self.target != kind {
			return Vec::new();
		}
		let Ok(Some(items)) = timeout(PREVIEW_WAIT, self.result.clone()).await else {
			return Vec::new();
		};
		let mut items = items.lock().unwrap_or_else(|e| e.into_inner());
		if items.iter().all(|(id, _)| ids.binary_search(id).is_ok()) {
			return std::mem::take(&mut *items);
		}
		items
			.extract_if(.., |(id, _)| ids.binary_search(id).is_ok())
			.collect()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_single_category_searches_request_a_preview() {
		assert_eq!(preview_target([20, 20, 20]), None);
		assert_eq!(preview_target([5, 0, 0]), Some(ItemKind::Song));
		assert_eq!(preview_target([0, 7, 0]), Some(ItemKind::Album));
		assert_eq!(preview_target([0, 0, 8]), Some(ItemKind::Artist));
		assert_eq!(preview_target([0, 0, 0]), None);
		assert_eq!(preview_target([1, 1, 0]), None);
	}

	#[tokio::test]
	async fn exact_lookups_never_wait_for_unrelated_search_results() {
		let preview = SearchPreview {
			target: ItemKind::Artist,
			result: async { panic!("unexpected artist lookup") }
				.boxed()
				.shared(),
		};
		assert!(preview.matching(ItemKind::Song, &[42]).await.is_empty());
	}

	#[tokio::test]
	async fn search_preview_moves_only_matching_ids_and_keeps_other_pages() {
		let items = vec![(3, Metadata::default()), (1, Metadata::default())];
		let preview = SearchPreview {
			target: ItemKind::Album,
			result: async move { Some(Arc::new(Mutex::new(items))) }
				.boxed()
				.shared(),
		};
		preview.start().await;
		assert!(preview.matching(ItemKind::Song, &[1]).await.is_empty());
		let albums = preview.matching(ItemKind::Album, &[1, 2]).await;
		assert!(albums.iter().map(|r| r.0).eq([1]));
		assert!(preview.matching(ItemKind::Album, &[1]).await.is_empty());
		assert!(preview.matching(ItemKind::Artist, &[1]).await.is_empty());
		let next = preview.matching(ItemKind::Album, &[3]).await;
		assert!(next.iter().map(|r| r.0).eq([3]));
	}
}
