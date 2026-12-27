use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::Notify;

const MAX_PENDING: usize = 4096;
static PENDING: LazyLock<Mutex<HashMap<MissKey, Arc<Notify>>>> = LazyLock::new(Mutex::default);
static SPACE: LazyLock<Arc<Notify>> = LazyLock::new(Arc::default);

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) enum MissKey {
	Entity(&'static str, i64),
	Categories(Arc<str>),
	UserMixes(i64, Arc<str>),
}

pub(super) struct MissGate(MissKey);

impl MissKey {
	pub(super) async fn claim_or_wait(self) -> Option<MissGate> {
		let wait = {
			let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
			if let Some(notify) = pending.get(&self) {
				Arc::clone(notify).notified_owned()
			} else if pending.len() == MAX_PENDING {
				Arc::clone(&SPACE).notified_owned()
			} else {
				pending.insert(self.clone(), Arc::new(Notify::new()));
				return Some(MissGate(self));
			}
		};
		wait.await;
		None
	}
}

impl Drop for MissGate {
	fn drop(&mut self) {
		let (notify, full) = {
			let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
			let full = pending.len() == MAX_PENDING;
			(pending.remove(&self.0), full)
		};
		if let Some(notify) = notify {
			notify.notify_waiters();
		}
		if full {
			SPACE.notify_waiters();
		}
	}
}
