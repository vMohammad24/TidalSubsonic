use super::{BATCH_SIZE, Cache, LazyLock, Scope};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;

const MAX_PAGES: usize = 64;
pub(super) type Ticket = Arc<OnceCell<()>>;

struct Page {
	ids: Arc<Vec<i64>>,
	done: Ticket,
	sealed: bool,
}

impl Page {
	fn seal(&mut self) {
		if !self.sealed {
			Arc::make_mut(&mut self.ids).sort_unstable();
			self.sealed = true;
		}
	}
}

#[derive(Default)]
pub(super) struct Queue(Mutex<Vec<Page>>);

static QUEUES: LazyLock<Cache<Scope, Arc<Queue>>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(256)
		.time_to_idle(Duration::from_secs(10))
		.build()
});

impl Queue {
	pub(super) fn for_scope(scope: &Scope) -> Arc<Self> {
		QUEUES.get_with_by_ref(scope, Arc::default)
	}

	pub(super) fn subscribe(&self, ids: &[i64]) -> Vec<Ticket> {
		let mut pages = self.0.lock().unwrap_or_else(|e| e.into_inner());
		pages.retain(|p| Arc::strong_count(&p.done) > 1);
		if let Some(page) = pages.last_mut()
			&& page.ids.len() + ids.len() > BATCH_SIZE
		{
			page.seal();
		}
		let mut tickets = Vec::with_capacity(1);
		for &id in ids {
			let page = if let Some(current) = pages.iter().find(|page| page.ids.contains(&id)) {
				current
			} else {
				if pages
					.last()
					.is_none_or(|p| p.sealed || p.ids.len() == BATCH_SIZE)
				{
					if pages.len() == MAX_PAGES {
						continue;
					}
					pages.push(Page {
						ids: Arc::new(Vec::with_capacity(BATCH_SIZE)),
						done: Ticket::default(),
						sealed: false,
					});
				}
				let Some(page) = pages.last_mut() else { break };
				Arc::make_mut(&mut page.ids).push(id);
				page
			};
			if !tickets.iter().any(|t| Arc::ptr_eq(t, &page.done)) {
				tickets.push(Arc::clone(&page.done));
			}
		}
		tickets
	}

	pub(super) fn seal(&self, ticket: &Ticket) -> Option<Arc<Vec<i64>>> {
		let mut pages = self.0.lock().unwrap_or_else(|e| e.into_inner());
		let page = pages.iter_mut().find(|p| Arc::ptr_eq(ticket, &p.done))?;
		page.seal();
		Some(Arc::clone(&page.ids))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::db::library::ItemKind;

	#[test]
	fn concurrent_album_pages_share_ids_and_seal_before_dispatch() {
		let queue = Queue::default();
		let a = queue.subscribe(&[4, 1, 4]);
		let b = queue.subscribe(&[2, 4, 3]);
		assert_eq!(a.len(), 1);
		assert_eq!(b.len(), 1);
		assert!(Arc::ptr_eq(&a[0], &b[0]));
		let sent = queue.seal(&a[0]).expect("dispatch");
		let c = queue.subscribe(&[2, 5]);
		assert_eq!(c.len(), 2);
		assert!(Arc::ptr_eq(&a[0], &c[0]));
		assert_eq!(sent.as_slice(), [1, 2, 3, 4]);
		assert_eq!(queue.seal(&c[1]).expect("next page").as_slice(), [5]);
	}

	#[test]
	fn album_batches_respect_page_limits_and_drop_cancelled_work() {
		let queue = Queue::default();
		let ids: Vec<_> = (1..=BATCH_SIZE as i64 + 3).collect();
		let pages = queue.subscribe(&ids);
		assert_eq!(pages.len(), 2);
		assert_eq!(queue.seal(&pages[0]).expect("full page").len(), BATCH_SIZE);
		assert_eq!(queue.seal(&pages[1]).expect("last page").len(), 3);
		drop(pages);
		let fresh = queue.subscribe(&[1]);
		assert_eq!(queue.seal(&fresh[0]).expect("new page").as_slice(), [1]);
	}

	#[test]
	fn a_request_that_fits_one_page_waits_on_one_ticket() {
		let queue = Queue::default();
		let a = queue.subscribe(&[5, 4, 3, 2, 1]);
		let b = queue.subscribe(&(10..28).collect::<Vec<_>>());
		assert_eq!(
			queue.seal(&a[0]).expect("small page").as_slice(),
			[1, 2, 3, 4, 5]
		);
		assert_eq!(b.len(), 1);
		assert_eq!(queue.seal(&b[0]).expect("large page").len(), 18);
	}

	#[test]
	fn batches_are_isolated_by_account_country_and_kind() {
		let scope = Scope {
			account: 99118,
			country: "US".into(),
			kind: ItemKind::Song,
		};
		let queue = Queue::for_scope(&scope);
		assert!(Arc::ptr_eq(&queue, &Queue::for_scope(&scope)));
		for other in [
			Scope {
				account: 99119,
				..scope.clone()
			},
			Scope {
				country: "GB".into(),
				..scope.clone()
			},
			Scope {
				kind: ItemKind::Album,
				..scope
			},
		] {
			assert!(!Arc::ptr_eq(&queue, &Queue::for_scope(&other)));
		}
	}
}
