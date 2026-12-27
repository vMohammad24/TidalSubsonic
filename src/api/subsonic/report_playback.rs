use super::interaction::{submit_playback, visible_track};
use super::middleware::SubsonicContext;
use super::models::SubsonicResponseWrapper;
use super::now_playing::{self, State, Timeline};
use super::response::SubsonicResponder;
use crate::db::DbManager;
use crate::util::http_client::QsQuery;
use actix_web::web;
use serde::Deserialize;
use std::time::Instant;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReportPlaybackQuery {
	media_id: Option<String>,
	media_type: Option<String>,
	position_ms: Option<String>,
	state: Option<String>,
	playback_rate: Option<String>,
	ignore_scrobble: Option<String>,
	#[serde(default, rename = "c")]
	client: String,
}

struct Report {
	id: String,
	client: String,
	timeline: Timeline,
	ignore_scrobble: bool,
}

impl ReportPlaybackQuery {
	fn parse(self) -> Result<Report, (i32, &'static str)> {
		let id = self
			.media_id
			.filter(|id| !id.trim().is_empty())
			.ok_or((10, "Missing mediaId"))?;
		match self.media_type.as_deref() {
			None | Some("") => return Err((10, "Missing mediaType")),
			Some("song") => {}
			_ => return Err((70, "Unsupported media type")),
		}
		let position_ms = self
			.position_ms
			.ok_or((10, "Missing positionMs"))?
			.parse::<i64>()
			.ok()
			.and_then(|value| u64::try_from(value).ok())
			.ok_or((0, "positionMs must be a non-negative integer"))?;
		let state = match self.state.as_deref() {
			Some("starting") => State::Starting,
			Some("playing") => State::Playing,
			Some("paused") => State::Paused,
			Some("stopped") => State::Stopped,
			None | Some("") => return Err((10, "Missing state")),
			_ => return Err((0, "Invalid playback state")),
		};
		let rate = self
			.playback_rate
			.as_deref()
			.unwrap_or("1")
			.parse::<f64>()
			.ok()
			.filter(|value| value.is_finite() && *value > 0.0)
			.ok_or((0, "playbackRate must be a finite positive number"))?;
		let ignore_scrobble = match self.ignore_scrobble.as_deref() {
			None | Some("0" | "false") => false,
			Some("1" | "true") => true,
			_ => return Err((0, "Invalid ignoreScrobble flag")),
		};
		Ok(Report {
			id,
			client: self.client,
			timeline: Timeline {
				state,
				position_ms,
				rate,
			},
			ignore_scrobble,
		})
	}
}

pub(super) async fn report_playback(
	query: QsQuery<ReportPlaybackQuery>,
	ctx: web::ReqData<SubsonicContext>,
	db: web::Data<DbManager>,
) -> SubsonicResponder {
	let received = Instant::now();
	let report = match query.0.parse() {
		Ok(report) => report,
		Err((code, message)) => {
			return SubsonicResponder(SubsonicResponseWrapper::error(code, message));
		}
	};
	let Some(track) = visible_track(&ctx, &report.id).await else {
		return SubsonicResponder(SubsonicResponseWrapper::error(70, "Song not found"));
	};
	let submit = !report.ignore_scrobble && report.timeline.earns_play(track.duration);
	if let Some(player_id) =
		now_playing::record(&ctx, &track, report.client, report.timeline, received)
		&& submit
	{
		let response = submit_playback(ctx.clone(), db, track).await;
		if response.0.response.error.is_some() {
			now_playing::failed_stop(&ctx, player_id, received);
		}
		return response;
	}
	SubsonicResponder(SubsonicResponseWrapper::ok())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parse(value: &str) -> Result<Report, (i32, &'static str)> {
		serde_qs::from_str::<ReportPlaybackQuery>(value)
			.expect("query")
			.parse()
	}

	#[test]
	fn reports_require_complete_valid_timelines_and_default_rate_and_scrobbling() {
		let report =
			parse("mediaId=123&mediaType=song&positionMs=0&state=starting").expect("valid report");
		assert_eq!(report.timeline.state, State::Starting);
		assert_eq!(report.timeline.rate, 1.0);
		assert!(!report.ignore_scrobble);
		for missing in [
			"mediaType=song&positionMs=1&state=playing",
			"mediaId=123&positionMs=1&state=playing",
			"mediaId=123&mediaType=song&state=playing",
			"mediaId=123&mediaType=song&positionMs=1",
		] {
			assert_eq!(parse(missing).err().map(|(code, _)| code), Some(10));
		}
		for invalid in [
			"positionMs=-1&state=playing",
			"positionMs=0&state=expired",
			"positionMs=0&state=playing&ignoreScrobble=maybe",
			"positionMs=0&state=paused&playbackRate=0",
			"positionMs=0&state=paused&playbackRate=NaN",
			"positionMs=0&state=paused&playbackRate=inf",
			"positionMs=0&state=paused&playbackRate=-1",
		] {
			let query = format!("mediaId=123&mediaType=song&{invalid}");
			assert_eq!(parse(&query).err().map(|(code, _)| code), Some(0));
		}
		assert!(parse("mediaId=123&mediaType=podcast&positionMs=0&state=playing").is_err());
	}
}
