use super::{BATCH_SIZE, BUDGET, ItemKind, KINDS, Kind, Metadata, SubsonicContext};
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
type Groups = Arc<Mutex<[Entries; KINDS.len()]>>;
type Lookup<'a> = Shared<BoxFuture<'a, Option<Groups>>>;

pub(in crate::api::subsonic) struct SearchPreview<'a> {
	tracks: Option<Lookup<'a>>,
	other: Option<Lookup<'a>>,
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
		let mixed = match sizes.iter().filter(|&&n| n > 0).count() {
			3 => true,
			1 => false,
			_ => return None,
		};
		let fetch = |kind| {
			async move {
				let _permit = PREVIEWS.try_acquire().ok()?;
				let groups = timeout(BUDGET, api.search_metadata(query, kind, mixed))
					.await
					.ok()?
					.ok()?;
				Some(Arc::new(Mutex::new(groups)))
			}
			.boxed()
			.shared()
		};
		Some(Self {
			tracks: (sizes[0] > 0).then(|| fetch(Kind::Track)),
			other: if sizes[1] > 0 {
				Some(fetch(Kind::Album))
			} else if sizes[2] > 0 {
				Some(fetch(Kind::Artist))
			} else {
				None
			},
		})
	}

	pub(in crate::api::subsonic) async fn start(&self) {
		tokio::join!(self.lookup(ItemKind::Song), self.lookup(ItemKind::Album));
	}

	async fn lookup(&self, kind: ItemKind) -> Option<Groups> {
		let work = match kind {
			ItemKind::Song => &self.tracks,
			_ => &self.other,
		};
		work.as_ref()?.clone().await
	}

	pub(super) async fn matching(&self, kind: ItemKind, ids: &[i64]) -> Entries {
		let Ok(Some(groups)) = timeout(PREVIEW_WAIT, self.lookup(kind)).await else {
			return Vec::new();
		};
		let mut groups = groups.lock().unwrap_or_else(|e| e.into_inner());
		let items = &mut groups[kind as usize];
		if items.iter().all(|(id, _)| ids.binary_search(id).is_ok()) {
			return std::mem::take(items);
		}
		items
			.extract_if(.., |(id, _)| ids.binary_search(id).is_ok())
			.collect()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn search_preview_moves_only_matching_ids_and_keeps_other_kinds_and_pages() {
		let groups = Arc::new(Mutex::new([
			Vec::new(),
			vec![(3, Metadata::default()), (1, Metadata::default())],
			vec![(1, Metadata::default())],
		]));
		let preview = SearchPreview {
			tracks: None,
			other: Some(async move { Some(groups) }.boxed().shared()),
		};
		preview.start().await;
		assert!(preview.matching(ItemKind::Song, &[1]).await.is_empty());
		let albums = preview.matching(ItemKind::Album, &[1, 2]).await;
		assert!(albums.iter().map(|r| r.0).eq([1]));
		assert!(preview.matching(ItemKind::Album, &[1]).await.is_empty());
		let artists = preview.matching(ItemKind::Artist, &[1]).await;
		assert!(artists.iter().map(|r| r.0).eq([1]));
		let next = preview.matching(ItemKind::Album, &[3]).await;
		assert!(next.iter().map(|r| r.0).eq([3]));
	}
}
