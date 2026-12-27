use super::mapping::map_tidal_track_ref_with_starred;
use super::middleware::SubsonicContext;
use super::models::{NowPlaying, NowPlayingEntry, SubsonicResponseWrapper};
use super::response::SubsonicResponder;
use crate::tidal::models::entities::Track;
use actix_web::web;
use moka::{ops::compute::Op, sync::Cache};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
	Legacy,
	Starting,
	Playing,
	Paused,
	Stopped,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Timeline {
	pub state: State,
	pub position_ms: u64,
	pub rate: f64,
}

impl Timeline {
	pub(super) fn earns_play(self, duration_secs: i64) -> bool {
		self.state == State::Stopped
			&& duration_secs > 0
			&& self.position_ms >= (duration_secs as u64).saturating_mul(500).min(240_000)
	}

	fn position(self, elapsed: Duration, duration_ms: u64) -> u64 {
		let advance = match self.state {
			State::Legacy | State::Playing => (elapsed.as_secs_f64() * 1000.0 * self.rate) as u64,
			_ => 0,
		};
		self.position_ms.saturating_add(advance).min(duration_ms)
	}

	fn expired(self, elapsed: Duration, duration_ms: u64) -> bool {
		let remaining_ms = duration_ms.saturating_sub(self.position_ms);
		match self.state {
			State::Paused | State::Stopped => elapsed >= Duration::from_mins(30),
			State::Legacy => elapsed >= Duration::from_millis(remaining_ms),
			State::Starting | State::Playing => {
				elapsed.as_secs_f64() >= remaining_ms as f64 / 1000.0 / self.rate + 5.0
			}
		}
	}
}

struct Playing {
	account: Option<i64>,
	track: Arc<Track>,
	client: String,
	player_id: u32,
	timeline: Timeline,
	received: Instant,
}

impl Playing {
	fn duration_ms(&self) -> u64 {
		if self.track.duration > 0 {
			(self.track.duration as u64).saturating_mul(1000)
		} else {
			300_000
		}
	}

	fn expired(&self, now: Instant) -> bool {
		self.timeline.expired(
			now.saturating_duration_since(self.received),
			self.duration_ms(),
		)
	}
}

const MAX_PLAYERS_PER_USER: usize = 8;

static PLAYING: LazyLock<Cache<String, Vec<Arc<Playing>>>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(10_000)
		.weigher(|_: &String, sessions: &Vec<Arc<Playing>>| sessions.len() as u32)
		.time_to_live(Duration::from_hours(6))
		.build()
});

pub(super) fn invalidate(username: &str) {
	PLAYING.invalidate(username);
}

pub(super) fn start(
	ctx: &SubsonicContext,
	track: &Arc<Track>,
	client: String,
	position: u64,
	received: Instant,
) {
	let _ = record(
		ctx,
		track,
		client,
		Timeline {
			state: State::Legacy,
			position_ms: position.saturating_mul(1000),
			rate: 1.0,
		},
		received,
	);
}

pub(super) fn record(
	ctx: &SubsonicContext,
	track: &Arc<Track>,
	client: String,
	timeline: Timeline,
	received: Instant,
) -> Option<u32> {
	let account = ctx.tidal_api.user_id();
	let mut accepted = None;
	PLAYING
		.entry_by_ref(ctx.user.as_str())
		.and_compute_with(|entry| {
			let mut sessions = entry.map(|e| e.into_value()).unwrap_or_default();
			sessions.retain(|s| s.account == account && !s.expired(received));
			let player_id = if let Some(index) = sessions.iter().position(|s| s.client == client) {
				let previous = &sessions[index];
				let same_track = previous.track.id == track.id;
				let stale = match (previous.timeline.state, timeline.state) {
					(State::Stopped, State::Stopped) | (State::Playing, State::Starting) => {
						same_track
					}
					(_, State::Stopped) => !same_track,
					_ => false,
				};
				if previous.received > received || stale {
					return Op::Nop;
				}
				sessions.remove(index).player_id
			} else {
				sessions.truncate(MAX_PLAYERS_PER_USER - 1);
				(1..)
					.find(|&id| !sessions.iter().any(|s| s.player_id == id))
					.unwrap_or(1)
			};
			accepted = Some(player_id);
			sessions.insert(
				0,
				Arc::new(Playing {
					account,
					track: Arc::clone(track),
					client,
					player_id,
					timeline,
					received,
				}),
			);
			Op::Put(sessions)
		});
	accepted
}

pub(super) fn finish(
	ctx: &SubsonicContext,
	client: &str,
	entries: &[crate::db::library::Play<'_>],
	received: Instant,
) {
	remove_if(ctx, |playing| {
		playing.received <= received
			&& playing.client == client
			&& playing.timeline.state == State::Legacy
			&& entries
				.iter()
				.any(|entry| entry.track_id.parse() == Ok(playing.track.id))
	});
}

pub(super) fn failed_stop(ctx: &SubsonicContext, player_id: u32, received: Instant) {
	remove_if(ctx, |playing| {
		playing.received == received
			&& playing.player_id == player_id
			&& playing.timeline.state == State::Stopped
	});
}

fn remove_if(ctx: &SubsonicContext, matches: impl Fn(&Playing) -> bool) {
	let account = ctx.tidal_api.user_id();
	PLAYING
		.entry_by_ref(ctx.user.as_str())
		.and_compute_with(|entry| {
			let Some(entry) = entry else { return Op::Nop };
			let mut sessions = entry.into_value();
			let Some(index) = sessions
				.iter()
				.position(|s| s.account == account && matches(s))
			else {
				return Op::Nop;
			};
			sessions.remove(index);
			if sessions.is_empty() {
				Op::Remove
			} else {
				Op::Put(sessions)
			}
		});
}

fn current_entries(ctx: &SubsonicContext) -> Vec<NowPlayingEntry> {
	let Some(sessions) = PLAYING.get(ctx.user.as_str()) else {
		return Vec::new();
	};
	let now = Instant::now();
	let starred = ctx.starred_lookup();
	let starred = starred.read();
	sessions
		.iter()
		.filter_map(|playing| {
			if playing.account != ctx.tidal_api.user_id()
				|| playing.expired(now)
				|| !ctx.visibility.allows_track(&playing.track)
			{
				return None;
			}
			let state = match playing.timeline.state {
				State::Legacy | State::Playing => "playing",
				State::Starting => "starting",
				State::Paused => "paused",
				State::Stopped => return None,
			};
			let elapsed = now.saturating_duration_since(playing.received);
			Some(NowPlayingEntry {
				username: ctx.user.clone(),
				minutes_ago: elapsed.as_secs() / 60,
				player_id: playing.player_id,
				player_name: playing.client.clone(),
				state: state.into(),
				position_ms: playing.timeline.position(elapsed, playing.duration_ms()),
				playback_rate: playing.timeline.rate,
				song: map_tidal_track_ref_with_starred(&playing.track, &starred, None, None),
			})
		})
		.collect()
}

pub(super) async fn get_now_playing(ctx: web::ReqData<SubsonicContext>) -> SubsonicResponder {
	let mut resp = SubsonicResponseWrapper::ok();
	resp.response.now_playing = Some(NowPlaying {
		entry: current_entries(&ctx),
	});
	resp.enrich(&ctx).await;
	SubsonicResponder(resp)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_playing_advances_and_the_clock_stops_at_track_duration() {
		let mut timeline = Timeline {
			state: State::Starting,
			position_ms: 10_000,
			rate: 2.0,
		};
		let elapsed = Duration::from_secs(5);
		assert_eq!(timeline.position(elapsed, 30_000), 10_000);
		timeline.state = State::Playing;
		assert_eq!(timeline.position(elapsed, 30_000), 20_000);
		assert_eq!(timeline.position(Duration::from_secs(11), 30_000), 30_000);
		assert!(!timeline.expired(Duration::from_secs(14), 30_000));
		assert!(timeline.expired(Duration::from_secs(15), 30_000));
		timeline.state = State::Paused;
		assert_eq!(timeline.position(elapsed, 30_000), 10_000);
		assert!(!timeline.expired(Duration::from_mins(29), 30_000));
		assert!(timeline.expired(Duration::from_mins(30), 30_000));
	}

	#[test]
	fn only_a_qualifying_stop_counts_as_a_play() {
		let mut timeline = Timeline {
			state: State::Playing,
			position_ms: 240_000,
			rate: 1.0,
		};
		assert!(!timeline.earns_play(120));
		timeline.state = State::Stopped;
		assert!(!timeline.earns_play(0));
		assert!(timeline.earns_play(1200));
		timeline.position_ms -= 1;
		assert!(!timeline.earns_play(1200));
		timeline.position_ms = 60_500;
		assert!(timeline.earns_play(121));
		timeline.position_ms -= 1;
		assert!(!timeline.earns_play(121));
	}
}
