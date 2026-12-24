use super::ChunkError;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone)]
pub struct MediaGate {
	paused: watch::Sender<bool>,
	observer: Option<Arc<dyn Fn(Option<u64>) + Send + Sync>>,
}

impl Default for MediaGate {
	fn default() -> Self {
		Self {
			paused: watch::Sender::new(false),
			observer: None,
		}
	}
}

impl MediaGate {
	pub fn with_observer(observer: impl Fn(Option<u64>) + Send + Sync + 'static) -> Self {
		Self {
			observer: Some(Arc::new(observer)),
			..Self::default()
		}
	}

	pub fn is_paused(&self) -> bool {
		*self.paused.borrow()
	}

	pub fn pause(&self) {
		self.paused
			.send_if_modified(|p| !std::mem::replace(p, true));
	}

	pub fn resume(&self) {
		self.paused.send_if_modified(std::mem::take);
	}

	pub fn cancelled(&self) -> impl Future<Output = ()> + Send + 'static {
		cancelled(self.paused.subscribe())
	}

	pub(super) fn guard(&self) -> MediaGuard {
		MediaGuard(Some((self.clone(), self.paused.subscribe())))
	}
}

async fn cancelled(mut state: watch::Receiver<bool>) {
	if !*state.borrow() {
		let _ = state.changed().await;
	}
}

#[derive(Clone, Default)]
pub(super) struct MediaGuard(Option<(MediaGate, watch::Receiver<bool>)>);

impl MediaGuard {
	pub(super) async fn run<T>(
		&self,
		fetch: impl Future<Output = Result<T, ChunkError>>,
	) -> Result<T, ChunkError> {
		let Some((gate, state)) = &self.0 else {
			return fetch.await;
		};
		let result = tokio::select! {
			biased;
			_ = cancelled(state.clone()) => return Err(ChunkError::Cooldown),
			result = fetch => result,
		};
		let hint = match &result {
			Err(ChunkError::RateLimitAfter(secs)) => Some(*secs),
			Err(ChunkError::UpstreamStatus(reqwest::StatusCode::TOO_MANY_REQUESTS)) => None,
			_ => return result,
		};
		if let Some(observer) = &gate.observer {
			observer(hint);
		}
		gate.pause();
		result
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::media::{ChunkFetchConfig, ParsedManifest, open_manifest_stream_with_gate};
	use crate::session::test_http::{MockResponse, MockServer};
	use std::time::Duration;
	use tokio::time::timeout;

	fn bts(url: &str) -> ParsedManifest {
		ParsedManifest::Bts {
			urls: vec![url.to_owned()],
			mime_type: None,
		}
	}

	#[tokio::test]
	async fn a_paused_generation_stays_cancelled_after_resume() {
		let gate = MediaGate::default();
		let stale = gate.guard();
		let pending = gate.cancelled();
		gate.pause();
		assert!(gate.is_paused());
		let paused = gate.cancelled();
		gate.resume();
		assert!(!gate.is_paused());
		timeout(Duration::from_secs(1), async {
			pending.await;
			paused.await;
		})
		.await
		.unwrap();
		assert!(matches!(
			stale
				.run::<()>(async {
					panic!("old stream must not restart");
				})
				.await,
			Err(ChunkError::Cooldown)
		));
		assert_eq!(gate.guard().run(async { Ok(12) }).await.unwrap(), 12);
	}

	#[tokio::test]
	async fn a_throttled_bts_probe_interrupts_an_active_dash_request() {
		let (sender, mut observed) = tokio::sync::mpsc::unbounded_channel();
		let gate = MediaGate::with_observer(move |hint| sender.send(hint).unwrap());
		let ready = Arc::new(tokio::sync::Notify::new());
		let signal = Arc::clone(&ready);
		let server = MockServer::start(move |req| {
			let signal = Arc::clone(&signal);
			async move {
				if req.path == "/slow" {
					signal.notify_one();
					std::future::pending().await
				} else {
					MockResponse::json(429, "").with_header("Retry-After", "124")
				}
			}
		})
		.await;
		let client = reqwest::Client::builder().no_proxy().build().unwrap();
		let config = ChunkFetchConfig::DEFAULT;
		let dash = ParsedManifest::Dash {
			urls: vec![format!("{}/slow", server.base_url)],
			mime_type: "audio/mp4".into(),
			remux_flac: None,
		};
		let peer = open_manifest_stream_with_gate(client.clone(), dash, None, config, &gate);
		let limited = async {
			ready.notified().await;
			open_manifest_stream_with_gate(
				client.clone(),
				bts(&server.base_url),
				None,
				config,
				&gate,
			)
			.await
		};
		let (cancelled, rejection) = timeout(Duration::from_secs(2), async {
			tokio::join!(peer, limited)
		})
		.await
		.unwrap();
		assert!(matches!(cancelled, Err(ChunkError::Cooldown)));
		assert!(matches!(rejection, Err(ChunkError::RateLimitAfter(124))));
		assert_eq!(observed.try_recv().unwrap(), Some(124));
		assert!(gate.is_paused());
		let blocked =
			open_manifest_stream_with_gate(client, bts(&server.base_url), None, config, &gate)
				.await;
		assert!(matches!(blocked, Err(ChunkError::Cooldown)));
		assert!(observed.try_recv().is_err());
	}

	#[tokio::test]
	async fn a_buffered_rate_limit_is_reported_even_when_the_first_segment_stalls() {
		let (sender, mut observed) = tokio::sync::mpsc::unbounded_channel();
		let gate = MediaGate::with_observer(move |hint| sender.send(hint).unwrap());
		let server = MockServer::start(|req| async move {
			if req.path == "/slow" {
				std::future::pending().await
			} else {
				MockResponse::json(429, "")
			}
		})
		.await;
		let urls = ["slow", "limited"]
			.map(|s| format!("{}/{s}", server.base_url))
			.to_vec();
		let request = crate::media::dash::open_dash_inner(
			urls,
			reqwest::Client::builder().no_proxy().build().unwrap(),
			2,
			ChunkFetchConfig::DEFAULT,
			None,
			None,
			gate.guard(),
		);
		let result = timeout(Duration::from_secs(2), request).await.unwrap();
		assert!(matches!(result, Err(ChunkError::Cooldown)));
		assert_eq!(observed.try_recv().unwrap(), None);
		assert!(gate.is_paused());
	}
}
