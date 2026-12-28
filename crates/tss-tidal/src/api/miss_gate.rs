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
		match self.try_claim() {
			Ok(gate) => Some(gate),
			Err(wait) => {
				wait.await;
				None
			}
		}
	}

	pub(super) fn try_claim(self) -> Result<MissGate, tokio::sync::futures::OwnedNotified> {
		let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(notify) = pending.get(&self) {
			return Err(Arc::clone(notify).notified_owned());
		}
		if pending.len() == MAX_PENDING {
			return Err(Arc::clone(&SPACE).notified_owned());
		}
		pending.insert(self.clone(), Arc::new(Notify::new()));
		Ok(MissGate(self))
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
