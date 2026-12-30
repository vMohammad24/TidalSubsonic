use super::{middleware::SubsonicContext, visibility::VisibilityPolicy};
use crate::util::http_client::with_merged_query_string;
use actix_web::{
	HttpResponse,
	body::{BoxBody, EitherBody, MessageBody, SizedStream},
	dev::{Service, ServiceRequest, ServiceResponse},
	http::{Method, StatusCode, header::HeaderMap},
	web::{Bytes, Data},
};
use futures_util::stream;
use std::{
	collections::HashMap,
	convert::Infallible,
	sync::{Arc, Mutex, MutexGuard, Weak},
	time::{Duration, Instant},
};
use tokio::sync::watch;

pub(crate) const WRITE_BUFFER: usize = 6 * 1024;
const CHUNK: usize = 8 * 1024;
const MAX_OVERLAP: Duration = Duration::from_secs(1);

fn body(bytes: Bytes, lease: Option<Arc<Lease>>) -> BoxBody {
	if bytes.len() <= WRITE_BUFFER {
		return BoxBody::new(bytes);
	}
	let len = bytes.len() as u64;
	let chunks = stream::unfold((bytes, lease), |(mut bytes, lease)| async move {
		if bytes.is_empty() {
			return None;
		}
		let chunk = bytes.split_to(CHUNK.min(bytes.len()));
		Some((Ok::<_, Infallible>(chunk), (bytes, lease)))
	});
	BoxBody::new(SizedStream::new(len, chunks))
}

#[derive(PartialEq, Eq, Hash)]
struct Key {
	user: String,
	account: i64,
	country: Arc<str>,
	local_favorites: bool,
	pending: bool,
	format: &'static str,
	path: String,
	query: String,
}

struct Reply {
	bytes: Bytes,
	headers: HeaderMap,
	ready: Instant,
}

struct Slot {
	lease: Weak<Lease>,
	visibility: VisibilityPolicy,
	reply: watch::Receiver<Option<Reply>>,
}

#[derive(Default)]
pub(crate) struct Reads(Mutex<HashMap<Arc<Key>, Slot>>);

struct Lease {
	reads: Data<Reads>,
	key: Arc<Key>,
}

impl Drop for Lease {
	fn drop(&mut self) {
		let mut active = self.reads.active();
		if active
			.get(&self.key)
			.is_some_and(|slot| std::ptr::eq(slot.lease.as_ptr(), self))
		{
			active.remove(&self.key);
		}
	}
}

struct Write(Data<Reads>);

impl Drop for Write {
	fn drop(&mut self) {
		self.0.active().clear();
	}
}

enum Read {
	Lead(Arc<Lease>, watch::Sender<Option<Reply>>),
	Join(Arc<Lease>, watch::Receiver<Option<Reply>>),
}

impl Reads {
	fn active(&self) -> MutexGuard<'_, HashMap<Arc<Key>, Slot>> {
		self.0.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn join(reads: &Data<Self>, key: Key, visibility: &VisibilityPolicy) -> Read {
		let mut active = reads.active();
		if let Some(slot) = active.get(&key)
			&& slot.visibility.same_snapshot(visibility)
			&& slot
				.reply
				.borrow()
				.as_ref()
				.is_none_or(|reply| reply.ready.elapsed() < MAX_OVERLAP)
			&& let Some(lease) = slot.lease.upgrade()
		{
			return Read::Join(lease, slot.reply.clone());
		}
		let key = Arc::new(key);
		let lease = Arc::new(Lease {
			reads: reads.clone(),
			key: Arc::clone(&key),
		});
		let (sender, reply) = watch::channel(None);
		active.insert(
			key,
			Slot {
				lease: Arc::downgrade(&lease),
				visibility: visibility.clone(),
				reply,
			},
		);
		Read::Lead(lease, sender)
	}
}

fn params(query: &str) -> Option<String> {
	if query.len() > 4096 {
		return None;
	}
	let mut result = String::new();
	for pair in query.split('&') {
		let (key, _) = pair.split_once('=')?;
		match key {
			"u" | "p" | "t" | "s" | "v" | "c" | "f" => continue,
			"id" | "artist" | "artistId" | "query" | "count" | "musicFolderId" | "artistCount"
			| "artistOffset" | "albumOffset" | "albumCount" | "songCount" | "songOffset" => (),
			_ => return None,
		}
		if !result.is_empty() {
			result.push('&')
		}
		result.push_str(pair);
	}
	Some(result)
}

fn key(req: &ServiceRequest, ctx: &SubsonicContext, path: &str) -> Option<Key> {
	if !matches!(ctx.format, "json" | "xml") || !matches!(*req.method(), Method::GET | Method::POST)
	{
		return None;
	}
	Some(Key {
		user: ctx.user.clone(),
		account: ctx.tidal_api.user_id()?,
		country: ctx.tidal_api.catalog_country(),
		local_favorites: ctx.use_favorites,
		pending: ctx.favorites_were_pending(),
		format: ctx.format,
		path: path.to_owned(),
		query: match path {
			"getQueue" | "getPlayQueue" | "getPlayQueueByIndex" => String::new(),
			_ => with_merged_query_string(req.request(), params)?,
		},
	})
}

pub(super) async fn serve<S, B>(
	service: &S,
	req: ServiceRequest,
	ctx: &SubsonicContext,
) -> Result<ServiceResponse<EitherBody<B>>, actix_web::Error>
where
	S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = actix_web::Error>,
	B: MessageBody + 'static,
{
	let reads = req.app_data::<Data<Reads>>();
	let path = req.path().strip_suffix(".view").unwrap_or(req.path());
	let path = path.strip_prefix("/rest/").unwrap_or_default();
	let read = match path {
		"getPlayQueue"
		| "getPlayQueueByIndex"
		| "getQueue"
		| "search3"
		| "search2"
		| "search"
		| "getAlbum"
		| "getArtist"
		| "getSong"
		| "getTopSongs"
		| "getSimilarSongs"
		| "getSimilarSongs2" => {
			reads.and_then(|r| key(&req, ctx, path).map(|k| Reads::join(r, k, &ctx.visibility)))
		}
		"savePlayQueue"
		| "savePlayQueueByIndex"
		| "saveQueue"
		| "star"
		| "unstar"
		| "setRating"
		| "scrobble"
		| "reportPlayback"
		| "createBookmark"
		| "deleteBookmark" => {
			let _write = reads.cloned().map(Write);
			return service
				.call(req)
				.await
				.map(ServiceResponse::map_into_left_body);
		}
		"stream" | "download" | "getCoverArt" | "getAvatar" => {
			return service
				.call(req)
				.await
				.map(ServiceResponse::map_into_left_body);
		}
		_ => None,
	};

	let leader = match read {
		Some(Read::Join(lease, mut receiver)) => {
			if let Ok(value) = receiver.wait_for(Option::is_some).await
				&& let Some(reply) = value.as_ref()
			{
				let mut res = HttpResponse::Ok().finish();
				*res.headers_mut() = reply.headers.clone();
				return Ok(req
					.into_response(res.set_body(body(reply.bytes.clone(), Some(lease))))
					.map_into_right_body());
			}
			None
		}
		Some(Read::Lead(lease, sender)) => Some((lease, sender)),
		None => None,
	};
	let response = service.call(req).await?;
	let (req, res) = response.into_parts();
	let (head, b) = res.into_parts();
	let bytes = match b.try_into_bytes() {
		Ok(bytes) => bytes,
		Err(b) => return Ok(ServiceResponse::new(req, head.set_body(b)).map_into_left_body()),
	};
	let lease = leader.map(|(lease, sender)| {
		if head.status() == StatusCode::OK
			&& (bytes.len() > WRITE_BUFFER || sender.receiver_count() > 1)
		{
			let _ = sender.send(Some(Reply {
				bytes: bytes.clone(),
				headers: head.headers().clone(),
				ready: Instant::now(),
			}));
		}
		lease
	});
	Ok(ServiceResponse::new(req, head.set_body(body(bytes, lease))).map_into_right_body())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::api::subsonic::middleware::SubsonicContextInner;
	use crate::tidal::{
		api::TidalApi,
		session::{Session, SessionOptions},
	};
	use actix_web::{
		body::{BodySize, to_bytes},
		dev::fn_service,
		test::TestRequest,
	};
	use std::cell::Cell;

	fn context(user: &str, account: i64, format: &'static str) -> SubsonicContext {
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(account);
		SubsonicContext::new(SubsonicContextInner {
			db: None,
			user: user.to_owned(),
			format,
			tidal_api: TidalApi::new(Arc::new(session), false),
			use_playlists: true,
			use_favorites: true,
			use_event_batch: false,
			visibility: VisibilityPolicy::default(),
		})
	}

	#[actix_web::test]
	async fn overlapping_reads_share_bytes_and_release_the_last_body()
	-> Result<(), actix_web::Error> {
		let reads = Data::new(Reads::default());
		let ctx = context("alice", 1, "json");
		let request = || {
			TestRequest::get()
				.uri("/rest/search3.view?query=A")
				.app_data(reads.clone())
				.to_srv_request()
		};
		let calls = Cell::new(0);
		let payload = Bytes::from(vec![42; CHUNK * 3 + 1]);
		let service = fn_service(|req: ServiceRequest| {
			calls.set(calls.get() + 1);
			let bytes = payload.clone();
			async move {
				tokio::task::yield_now().await;
				Ok(req.into_response(
					HttpResponse::Ok()
						.insert_header(("X-Total-Count", "17"))
						.body(bytes),
				))
			}
		});
		let (a, b) = tokio::try_join!(
			serve(&service, request(), &ctx),
			serve(&service, request(), &ctx)
		)?;
		assert_eq!(calls.get(), 1);
		for response in [a, b] {
			assert_eq!(
				response.headers().get("X-Total-Count").expect("count"),
				"17"
			);
			let mut body = Box::pin(response.into_body());
			assert_eq!(body.size(), BodySize::Sized(payload.len() as u64));
			let mut offset = 0;
			while let Some(chunk) = std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await {
				let chunk = chunk.expect("chunk");
				assert_eq!(chunk.len(), (payload.len() - offset).min(8 * 1024));
				assert_eq!(chunk.as_ptr(), payload[offset..].as_ptr());
				offset += chunk.len();
			}
			assert_eq!(offset, payload.len());
		}
		assert!(reads.active().is_empty());
		let fresh = serve(&service, request(), &ctx).await?;
		assert_eq!(to_bytes(fresh.into_body()).await.expect("payload"), payload);
		assert_eq!(calls.get(), 2);
		Ok(())
	}

	#[actix_web::test]
	async fn different_users_accounts_formats_and_filters_do_not_share_reads() {
		let req = TestRequest::get()
			.uri("/rest/getSong?id=42&u=alice&p=password&c=app&f=json")
			.to_srv_request();
		let ctx = context("alice", 1, "json");
		let make_key = |ctx: &SubsonicContext| key(&req, ctx, "getSong").expect("key");
		let first = make_key(&ctx);
		assert_eq!(first.query, "id=42");
		assert!(first != make_key(&context("bob", 1, "json")));
		assert!(first != make_key(&context("alice", 2, "json")));
		assert!(first != make_key(&context("alice", 1, "xml")));
		assert!(key(&req, &context("alice", 1, "jsonp"), "getSong").is_none());
		assert_ne!(params("id=42"), params("id=43"));
		assert_eq!(
			params("query=x&t=secret&s=salt"),
			Some("query=x".to_owned())
		);
		assert_eq!(params("id=42&unknown=value"), None);
		let reads = Data::new(Reads::default());
		let first = Reads::join(&reads, first, &ctx.visibility);
		let blocked = VisibilityPolicy::new([], [], [42]);
		let second = Reads::join(&reads, make_key(&ctx), &blocked);
		assert!(matches!(second, Read::Lead(..)));
		drop(first);
		assert!(matches!(
			Reads::join(&reads, make_key(&ctx), &blocked),
			Read::Join(..)
		));
	}

	#[actix_web::test]
	async fn cancellation_wakes_waiters_and_writes_invalidate_pending_reads() {
		let reads = Data::new(Reads::default());
		let req = TestRequest::get()
			.uri("/rest/getPlayQueue")
			.to_srv_request();
		let ctx = context("alice", 1, "json");
		let join = || {
			Reads::join(
				&reads,
				key(&req, &ctx, "getPlayQueue").expect("key"),
				&ctx.visibility,
			)
		};
		let leader = join();
		let Read::Join(lease, mut rx) = join() else {
			panic!("expected a waiter")
		};
		drop(leader);
		assert!(rx.changed().await.is_err());
		drop(lease);
		assert!(reads.active().is_empty());
		let old = join();
		drop(Write(reads.clone()));
		let new = join();
		assert!(matches!(new, Read::Lead(..)));
		drop(old);
		assert!(matches!(join(), Read::Join(..)));
		drop(new);
		assert!(reads.active().is_empty());
	}

	#[actix_web::test]
	async fn a_slow_reader_cannot_keep_a_queue_snapshot_current() {
		let reads = Data::new(Reads::default());
		let req = TestRequest::get()
			.uri("/rest/getPlayQueue")
			.to_srv_request();
		let ctx = context("alice", 1, "json");
		let join = || {
			Reads::join(
				&reads,
				key(&req, &ctx, "getPlayQueue").expect("key"),
				&ctx.visibility,
			)
		};
		let Read::Lead(first, sender) = join() else {
			panic!("expected an initial reader")
		};
		sender.send_replace(Some(Reply {
			bytes: Bytes::from_static(b"old"),
			headers: HeaderMap::new(),
			ready: Instant::now() - MAX_OVERLAP,
		}));
		let fresh = join();
		assert!(matches!(fresh, Read::Lead(..)));
		drop(first);
		assert!(matches!(join(), Read::Join(..)));
		drop(fresh);
		assert!(reads.active().is_empty());
	}
}
