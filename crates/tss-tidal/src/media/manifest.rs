use base64::{Engine as _, engine::general_purpose};
use serde::Deserialize;

use crate::models::PlaybackInfo;

use super::dash::DashManifestParser;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
	urls: Vec<String>,
	mime_type: Option<String>,
}

pub enum ParsedManifest {
	Bts {
		urls: Vec<String>,
		mime_type: Option<String>,
	},
	Dash {
		urls: Vec<String>,
		mime_type: String,
		remux_flac: Option<FlacRemux>,
	},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlacRemux {
	pub ticks: u64,
	pub timescale: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
	#[error("missing manifest")]
	Missing,
	#[error("invalid base64 manifest")]
	InvalidBase64,
	#[error("unsupported manifest")]
	Unsupported,
}

pub fn parse_playback_manifest(info: &PlaybackInfo) -> Result<ParsedManifest, ManifestError> {
	let manifest_b64 = info.manifest.as_deref().ok_or(ManifestError::Missing)?;
	let decoded = general_purpose::STANDARD
		.decode(manifest_b64)
		.map_err(|_| ManifestError::InvalidBase64)?;
	let decoded_str = String::from_utf8_lossy(&decoded);
	let mime_type = info.manifest_mime_type.as_deref().unwrap_or("");

	if mime_type == "application/vnd.tidal.bts" {
		let manifest: Manifest =
			serde_json::from_str(&decoded_str).map_err(|_| ManifestError::Unsupported)?;
		if manifest.urls.is_empty() {
			return Err(ManifestError::Unsupported);
		}
		Ok(ParsedManifest::Bts {
			urls: manifest.urls,
			mime_type: manifest.mime_type,
		})
	} else if mime_type == "application/dash+xml" {
		let manifest =
			DashManifestParser::parse(&decoded_str).map_err(|_| ManifestError::Unsupported)?;
		let remux_flac = (manifest.mime_type.contains("mp4")
			&& manifest.codecs.eq_ignore_ascii_case("flac"))
		.then_some(FlacRemux {
			ticks: manifest.total_ticks,
			timescale: manifest.timescale,
		});
		let content_type = if remux_flac.is_some() || manifest.mime_type.is_empty() {
			"audio/flac".to_string()
		} else {
			manifest.mime_type
		};
		Ok(ParsedManifest::Dash {
			urls: manifest.urls,
			mime_type: content_type,
			remux_flac,
		})
	} else {
		Err(ManifestError::Unsupported)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn dash_playback_info(codecs: &str) -> PlaybackInfo {
		let xml = format!(
			r#"<MPD><Period><AdaptationSet mimeType="audio/mp4" codecs="{codecs}"><Representation><SegmentTemplate timescale="96000" initialization="init.mp4" media="s$Number$.m4s" startNumber="1"><SegmentTimeline><S d="192000" r="1"/><S d="96000"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#
		);
		PlaybackInfo {
			manifest: Some(general_purpose::STANDARD.encode(xml)),
			manifest_mime_type: Some("application/dash+xml".to_string()),
			..Default::default()
		}
	}

	#[test]
	fn test_parse_playback_manifest_remuxes_only_flac_dash() {
		let Ok(ParsedManifest::Dash {
			mime_type,
			remux_flac,
			..
		}) = parse_playback_manifest(&dash_playback_info("flac"))
		else {
			panic!("expected dash manifest");
		};
		assert_eq!(mime_type, "audio/flac");
		let remux = remux_flac.expect("flac dash should be remuxed");
		assert_eq!(remux.ticks, 480_000);
		assert_eq!(remux.timescale, 96_000);

		let Ok(ParsedManifest::Dash {
			mime_type,
			remux_flac,
			..
		}) = parse_playback_manifest(&dash_playback_info("mp4a.40.2"))
		else {
			panic!("expected dash manifest");
		};
		assert_eq!(mime_type, "audio/mp4");
		assert!(remux_flac.is_none());
	}
}
