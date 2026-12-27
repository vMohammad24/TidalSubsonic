use super::mapping::map_tidal_track_ref_with_starred;
use super::middleware::SubsonicContext;
use super::models::{NowPlaying, NowPlayingEntry, SubsonicResponseWrapper};
use super::response::SubsonicResponder;
use crate::tidal::models::entities::Track;
use actix_web::web;
use moka::{ops::compute::Op, sync::Cache};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

struct Playing {
	account: Option<i64>,
	track: Arc<Track>,
	client: String,
	position: u64,
	received: Instant,
}

static PLAYING: LazyLock<Cache<String, Arc<Playing>>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(10_000)
		.time_to_live(Duration::from_hours(6))
		.build()
});

pub(super) fn invalidate(username: &str) {
	PLAYING.invalidate(username);
}

pub(super) fn start(
	ctx: &SubsonicContext,
	track: Arc<Track>,
	client: String,
	position: u64,
	received: Instant,
) {
	PLAYING
		.entry_by_ref(ctx.user.as_str())
		.and_compute_with(|entry| {
			if entry.is_some_and(|current| current.value().received > received) {
				return Op::Nop;
			}
			Op::Put(Arc::new(Playing {
				account: ctx.tidal_api.user_id(),
				track,
				client,
				position,
				received,
			}))
		});
}

pub(super) fn finish(
	ctx: &SubsonicContext,
	client: &str,
	entries: &[crate::db::library::Play<'_>],
	received: Instant,
) {
	PLAYING
		.entry_by_ref(ctx.user.as_str())
		.and_compute_with(|entry| {
			let Some(entry) = entry else { return Op::Nop };
			let playing = entry.value();
			if playing.account == ctx.tidal_api.user_id()
				&& playing.received <= received
				&& playing.client == client
				&& entries
					.iter()
					.any(|entry| entry.track_id.parse() == Ok(playing.track.id))
			{
				Op::Remove
			} else {
				Op::Nop
			}
		});
}

fn current_entry(ctx: &SubsonicContext) -> Option<NowPlayingEntry> {
	let playing = PLAYING.get(ctx.user.as_str())?;
	let elapsed = playing.received.elapsed();
	let duration = if playing.track.duration > 0 {
		playing.track.duration as u64
	} else {
		300
	};
	if playing.account != ctx.tidal_api.user_id()
		|| elapsed.as_secs() >= duration.saturating_sub(playing.position)
		|| !ctx.visibility.allows_track(&playing.track)
	{
		return None;
	}
	let starred = ctx.starred_lookup();
	Some(NowPlayingEntry {
		username: ctx.user.clone(),
		minutes_ago: elapsed.as_secs() / 60,
		player_id: 1,
		player_name: playing.client.clone(),
		state: "playing".into(),
		position_ms: playing
			.position
			.saturating_mul(1000)
			.saturating_add(elapsed.as_millis() as u64),
		playback_rate: 1.0,
		song: map_tidal_track_ref_with_starred(&playing.track, &starred.read(), None, None),
	})
}

pub(super) async fn get_now_playing(ctx: web::ReqData<SubsonicContext>) -> SubsonicResponder {
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.now_playing = Some(NowPlaying {
		entry: current_entry(&ctx).into_iter().collect(),
	});
	resp.enrich(&ctx).await;
	SubsonicResponder(resp)
}
