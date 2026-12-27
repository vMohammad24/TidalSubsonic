use crate::api::subsonic::models::{ReplayGain, Song};
use crate::tidal::api::{TidalApi, cache_ttl};
use crate::tidal::media::AudioFormat;
use crate::tidal::models::{PlaybackInfo, Quality};
use moka::sync::Cache;
use std::borrow::Cow;
use std::sync::LazyLock;

type PlaybackCache = Cache<(i64, i64), AudioDetails>;

static PLAYBACK: LazyLock<PlaybackCache> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(8192)
		.time_to_live(cache_ttl())
		.build()
});

#[derive(Clone, Default)]
struct AudioDetails {
	format: Option<AudioFormat>,
	size: Option<i64>,
	bit_rate: Option<i32>,
	sampling_rate: Option<u32>,
	bit_depth: Option<u32>,
	channel_count: Option<u32>,
	gain: ReplayGain,
}

pub(crate) struct PlaybackProbe {
	key: (i64, i64),
	details: AudioDetails,
}

impl PlaybackProbe {
	pub(crate) fn new(
		user_id: Option<i64>,
		id: i64,
		quality: Quality,
		info: &PlaybackInfo,
	) -> Option<Self> {
		if quality != Quality::HiRes || info.track_id.is_some_and(|track| track != id) {
			return None;
		}
		let channel_count = info
			.channel_count
			.filter(|n| *n > 0)
			.or_else(|| (info.audio_mode.as_deref() == Some("STEREO")).then_some(2));
		Some(Self {
			key: (user_id?, id),
			details: AudioDetails {
				bit_rate: info.bit_rate.filter(|rate| *rate > 0).map(|rate| {
					if rate >= 10_000 {
						rate.div_ceil(1000) as i32
					} else {
						rate as i32
					}
				}),
				sampling_rate: info.sample_rate.filter(|n| *n > 0),
				bit_depth: info.bit_depth.filter(|n| *n > 0),
				channel_count,
				gain: ReplayGain {
					track_gain: info.track_replay_gain,
					track_peak: info.track_peak_amplitude,
					album_gain: info.album_replay_gain,
					album_peak: info.album_peak_amplitude,
				},
				..Default::default()
			},
		})
	}

	pub(crate) fn with_stream(mut self, mime_type: &str, size: Option<u64>) -> Self {
		self.details.format = AudioFormat::from_content_type(mime_type);
		self.details.size = size.and_then(|s| i64::try_from(s).ok()).filter(|s| *s > 0);
		self
	}

	pub(crate) fn record(mut self, first_chunk: &[u8]) {
		let details = &mut self.details;
		if let Some((sampling_rate, channel_count, bit_depth)) = flac_stream_info(first_chunk) {
			details.format = Some(AudioFormat::Flac);
			details.sampling_rate = Some(sampling_rate);
			details.channel_count = Some(channel_count);
			details.bit_depth = Some(bit_depth);
		}
		if let Some(prev) = PLAYBACK.get(&self.key)
			&& prev.format == details.format
		{
			details.size = details.size.or(prev.size);
			details.bit_depth = details.bit_depth.or(prev.bit_depth);
			details.sampling_rate = details.sampling_rate.or(prev.sampling_rate);
			details.channel_count = details.channel_count.or(prev.channel_count);
		}
		PLAYBACK.insert(self.key, self.details);
	}
}

fn flac_stream_info(data: &[u8]) -> Option<(u32, u32, u32)> {
	if data.len() < 42
		|| !data.starts_with(b"fLaC")
		|| data[4] & 0x7f != 0
		|| data[5..8] != [0, 0, 34]
	{
		return None;
	}
	let bits = u32::from_be_bytes(data[18..22].try_into().ok()?);
	let rate = bits >> 12;
	let channels = ((bits >> 9) & 7) + 1;
	let depth = ((bits >> 4) & 31) + 1;
	(rate > 0 && depth >= 4).then_some((rate, channels, depth))
}

pub(crate) fn apply_cached_playback(song: &mut Song, api: &TidalApi, id: i64) {
	if let Some(user_id) = api.user_id()
		&& let Some(details) = PLAYBACK.get(&(user_id, id))
	{
		details.apply(song);
	}
}

impl AudioDetails {
	fn apply(self, song: &mut Song) {
		if let Some(format) = self.format {
			song.suffix = Cow::Borrowed(format.extension());
			song.content_type = Cow::Borrowed(match format {
				AudioFormat::Flac => "audio/flac",
				AudioFormat::Mp4 => "audio/mp4",
			});
		}
		song.bit_depth = self.bit_depth.or(song.bit_depth);
		song.sampling_rate = self.sampling_rate.or(song.sampling_rate);
		song.channel_count = self.channel_count.or(song.channel_count);
		if let Some(size) = self.size {
			song.size = size;
		}
		if let Some(rate) = self.bit_rate {
			song.bit_rate = rate;
		} else if song.duration > 0 && song.size > 0 {
			let rate = (song.size as f64 * 0.008 / song.duration as f64).round() as i32;
			if rate > 0 {
				song.bit_rate = rate;
			}
		}
		if self.gain.track_gain.is_some()
			|| self.gain.track_peak.is_some()
			|| self.gain.album_gain.is_some()
			|| self.gain.album_peak.is_some()
		{
			let gain = song.replay_gain.get_or_insert_default();
			gain.track_gain = self.gain.track_gain.or(gain.track_gain);
			gain.track_peak = self.gain.track_peak.or(gain.track_peak);
			gain.album_gain = self.gain.album_gain.or(gain.album_gain);
			gain.album_peak = self.gain.album_peak.or(gain.album_peak);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn caches_only_default_quality_details_for_the_matching_account_and_track() {
		let info = PlaybackInfo {
			track_id: Some(456),
			audio_mode: Some("STEREO".into()),
			track_replay_gain: Some(-4.1),
			album_replay_gain: Some(-3.2),
			album_peak_amplitude: Some(0.92),
			..Default::default()
		};
		assert!(PlaybackProbe::new(None, 456, Quality::HiRes, &info).is_none());
		assert!(PlaybackProbe::new(Some(1), 123, Quality::HiRes, &info).is_none());
		assert!(PlaybackProbe::new(Some(1), 456, Quality::High, &info).is_none());
		let mut header = [0_u8; 42];
		header[..8].copy_from_slice(b"fLaC\x80\0\0\x22");
		header[18..22].copy_from_slice(&((96_000_u32 << 12) | (1 << 9) | (23 << 4)).to_be_bytes());
		let probe = || {
			PlaybackProbe::new(Some(1), 456, Quality::HiRes, &info)
				.expect("matching default playback")
		};
		probe()
			.with_stream("audio/flac", Some(8_000_000))
			.record(&header);
		probe().with_stream("audio/flac", None).record(&[]);
		assert!(PLAYBACK.get(&(2, 456)).is_none());
		let mut song = Song {
			duration: 64,
			replay_gain: Some(ReplayGain {
				track_peak: Some(0.91),
				..Default::default()
			}),
			..Default::default()
		};
		PLAYBACK
			.get(&(1, 456))
			.expect("cached details")
			.apply(&mut song);
		assert_eq!(song.size, 8_000_000);
		assert_eq!(song.bit_rate, 1000);
		assert_eq!(song.sampling_rate, Some(96_000));
		assert_eq!(song.bit_depth, Some(24));
		assert_eq!(song.channel_count, Some(2));
		assert_eq!(song.suffix, "flac");
		let gain = song.replay_gain.expect("playback gain");
		assert_eq!(gain.track_gain, Some(-4.1));
		assert_eq!(gain.track_peak, Some(0.91));
		assert_eq!(gain.album_gain, Some(-3.2));
		assert_eq!(gain.album_peak, Some(0.92));
		PLAYBACK.invalidate(&(1, 456));
	}

	#[test]
	fn skips_truncated_and_invalid_streaminfo_headers() {
		assert_eq!(flac_stream_info(&[0; 42]), None);
		let mut header = [0_u8; 42];
		header[..8].copy_from_slice(b"fLaC\x80\0\0\x22");
		assert_eq!(flac_stream_info(&header[..20]), None);
		assert_eq!(flac_stream_info(&header), None);
		header[4] = 1;
		assert_eq!(flac_stream_info(&header), None);
	}
}
