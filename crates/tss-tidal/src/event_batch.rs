use base64::Engine;
use moka::Expiry;
use moka::future::Cache;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub(crate) const EVENT_BATCH_URL: &str = "https://ec.tidal.com/api/event-batch";
pub(crate) const MAX_EVENTS_PER_BATCH: usize = 10;
const APP_VERSION: &str = "2.222.0";
const ANDROID_API_LEVEL: &str = "37";
const FALLBACK_DEVICE_MODEL: &str = "Pixel 11";
const FALLBACK_DEVICE_VENDOR: &str = "Google";
const POSITIVE_CACHE_TTL: Duration = Duration::from_secs(3600);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedDeviceMetadata {
	pub metadata: DeviceMetadata,
	pub from_api: bool,
}

struct DeviceMetadataExpiry;

impl Expiry<(i64, Option<u64>), CachedDeviceMetadata> for DeviceMetadataExpiry {
	fn expire_after_create(
		&self,
		_key: &(i64, Option<u64>),
		value: &CachedDeviceMetadata,
		_current_time: Instant,
	) -> Option<Duration> {
		Some(if value.from_api {
			POSITIVE_CACHE_TTL
		} else {
			NEGATIVE_CACHE_TTL
		})
	}
}

pub(crate) static DEVICE_METADATA_CACHE: LazyLock<Cache<(i64, Option<u64>), CachedDeviceMetadata>> =
	LazyLock::new(|| {
		Cache::builder()
			.expire_after(DeviceMetadataExpiry)
			.max_capacity(1000)
			.build()
	});

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeviceMetadata {
	pub model: String,
	pub vendor: String,
}

impl Default for DeviceMetadata {
	fn default() -> Self {
		Self {
			model: FALLBACK_DEVICE_MODEL.to_string(),
			vendor: FALLBACK_DEVICE_VENDOR.to_string(),
		}
	}
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ClientsResponse {
	Items { items: Vec<UserClient> },
	List(Vec<UserClient>),
}

impl ClientsResponse {
	pub(crate) fn into_vec(self) -> Vec<UserClient> {
		match self {
			Self::Items { items } => items,
			Self::List(list) => list,
		}
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserClient {
	pub id: Option<u64>,
	pub name: Option<String>,
	pub last_login: Option<String>,
}

fn android_vendor(model: &str) -> Option<&'static str> {
	let lower = model.to_ascii_lowercase();
	match lower.as_str() {
		s if s.starts_with("pixel") || s.starts_with("google") => Some("Google"),
		s if s.starts_with("sm-") || s.starts_with("samsung") || s.starts_with("galaxy") => {
			Some("samsung")
		}
		s if s.starts_with("oneplus") => Some("OnePlus"),
		s if s.starts_with("xiaomi") || s.starts_with("redmi") || s.starts_with("poco") => {
			Some("Xiaomi")
		}
		s if s.starts_with("motorola") || s.starts_with("moto") => Some("motorola"),
		s if s.starts_with("nothing") => Some("Nothing"),
		s if s.starts_with("sony") || s.starts_with("xperia") => Some("Sony"),
		s if s.starts_with("asus") || s.starts_with("rog phone") || s.starts_with("zenfone") => {
			Some("asus")
		}
		s if s.starts_with("oppo") => Some("OPPO"),
		s if s.starts_with("vivo") => Some("vivo"),
		s if s.starts_with("huawei") => Some("HUAWEI"),
		s if s.starts_with("honor") => Some("HONOR"),
		s if s.starts_with("realme") => Some("realme"),
		s if s.starts_with("nokia") => Some("HMD Global"),
		s if s.starts_with("fairphone") => Some("Fairphone"),
		_ => None,
	}
}

pub(crate) fn device_metadata_from_clients(
	clients: &[UserClient],
	client_id: Option<u64>,
) -> DeviceMetadata {
	let is_android = |c: &&UserClient| {
		c.name
			.as_deref()
			.map(str::trim)
			.and_then(android_vendor)
			.is_some()
	};

	let picked = client_id
		.and_then(|cid| {
			clients
				.iter()
				.filter(is_android)
				.find(|c| c.id == Some(cid))
		})
		.or_else(|| {
			clients
				.iter()
				.filter(is_android)
				.max_by(|a, b| a.last_login.as_deref().cmp(&b.last_login.as_deref()))
		});

	let Some(model) = picked.and_then(|c| c.name.as_deref()).map(str::trim) else {
		return DeviceMetadata::default();
	};
	let Some(vendor) = android_vendor(model) else {
		return DeviceMetadata::default();
	};

	DeviceMetadata {
		vendor: vendor.to_string(),
		model: model.to_string(),
	}
}

#[derive(Clone, Debug)]
pub struct PlaybackEvent {
	pub track_id: i64,
	pub duration_secs: i64,
	pub end_ts_ms: i64,
	pub quality: String,
	pub audio_mode: String,
}

#[derive(Default)]
pub(crate) struct TokenClaims {
	pub uid: Option<u64>,
	pub cid: Option<u64>,
	pub sid: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ClaimU64 {
	Num(u64),
	Str(String),
}

impl ClaimU64 {
	fn into_u64(self) -> Option<u64> {
		match self {
			Self::Num(n) => Some(n),
			Self::Str(s) => s.parse().ok(),
		}
	}
}

#[derive(Deserialize)]
struct RawJwtClaims {
	uid: Option<ClaimU64>,
	cid: Option<ClaimU64>,
	sid: Option<String>,
}

pub(crate) fn extract_token_claims(access_token: &str) -> TokenClaims {
	let Some(payload_b64) = access_token.split('.').nth(1) else {
		tracing::debug!("Event batch access token missing JWT payload segment");
		return TokenClaims::default();
	};
	let Ok(payload_bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
		.decode(payload_b64)
		.or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
	else {
		tracing::debug!("Failed to base64-decode event batch JWT payload");
		return TokenClaims::default();
	};
	let Ok(raw) = serde_json::from_slice::<RawJwtClaims>(&payload_bytes) else {
		tracing::debug!("Failed to parse event batch JWT payload as JSON");
		return TokenClaims::default();
	};

	TokenClaims {
		uid: raw.uid.and_then(ClaimU64::into_u64),
		cid: raw.cid.and_then(ClaimU64::into_u64),
		sid: raw.sid,
	}
}

pub(crate) fn build_batch_form(
	events: &[PlaybackEvent],
	oauth_client_id: &str,
	access_token: &str,
	claims: &TokenClaims,
	now_ms: i64,
	device: &DeviceMetadata,
) -> Vec<(String, String)> {
	let user_id = claims.uid.map(Value::from).unwrap_or_else(|| json!(-1));
	let session_id = claims.sid.as_deref().unwrap_or("");
	let client_token = claims.cid.map(|c| c.to_string()).unwrap_or_default();
	let headers_json = json!({
		"client-id": oauth_client_id,
		"app-version": APP_VERSION,
		"os-name": "Android",
		"os-version": ANDROID_API_LEVEL,
		"device-model": device.model,
		"device-vendor": device.vendor,
		"consent-category": "NECESSARY",
		"requested-sent-timestamp": now_ms.to_string(),
		"authorization": access_token,
	})
	.to_string();

	let mut form = Vec::with_capacity(events.len() * 8);
	for (idx, ev) in events.iter().enumerate() {
		let duration_secs = ev.duration_secs.max(0);
		let start_ts_ms = ev.end_ts_ms - duration_secs * 1000;
		let track_id = ev.track_id.to_string();
		let body_json = json!({
			"group": "play_log",
			"version": 2,
			"ts": ev.end_ts_ms,
			"uuid": uuid::Uuid::new_v4().to_string(),
			"user": {
				"id": user_id,
				"clientId": claims.cid,
				"sessionId": session_id,
			},
			"client": {
				"token": client_token,
				"deviceType": "mobile",
				"version": APP_VERSION,
				"platform": "android",
			},
			"payload": {
				"playbackSessionId": uuid::Uuid::new_v4().to_string(),
				"isPostPaywall": true,
				"productType": "TRACK",
				"requestedProductId": track_id,
				"actualProductId": track_id,
				"actualAssetPresentation": "FULL",
				"actualAudioMode": ev.audio_mode,
				"actualQuality": ev.quality,
				"startTimestamp": start_ts_ms,
				"endTimestamp": ev.end_ts_ms,
				"startAssetPosition": 0.0,
				"endAssetPosition": duration_secs as f64,
				"actions": [],
				"sourceType": "ITEM",
				"sourceId": track_id,
			},
		})
		.to_string();

		let entry = idx + 1;
		form.extend([
			(
				format!("SendMessageBatchRequestEntry.{entry}.Id"),
				uuid::Uuid::new_v4().to_string(),
			),
			(
				format!("SendMessageBatchRequestEntry.{entry}.MessageBody"),
				body_json,
			),
			(
				format!("SendMessageBatchRequestEntry.{entry}.MessageAttribute.1.Name"),
				"Name".to_string(),
			),
			(
				format!(
					"SendMessageBatchRequestEntry.{entry}.MessageAttribute.1.Value.StringValue"
				),
				"playback_session".to_string(),
			),
			(
				format!("SendMessageBatchRequestEntry.{entry}.MessageAttribute.1.Value.DataType"),
				"String".to_string(),
			),
			(
				format!("SendMessageBatchRequestEntry.{entry}.MessageAttribute.2.Name"),
				"Headers".to_string(),
			),
			(
				format!(
					"SendMessageBatchRequestEntry.{entry}.MessageAttribute.2.Value.StringValue"
				),
				headers_json.clone(),
			),
			(
				format!("SendMessageBatchRequestEntry.{entry}.MessageAttribute.2.Value.DataType"),
				"String".to_string(),
			),
		]);
	}
	form
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_event_batch_form_encoding() {
		let encoded_claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.encode(r#"{"uid":900100,"cid":13110,"sid":"session-uuid-1"}"#);
		let access_token = format!("hdr.{encoded_claims}.sig");
		let claims = extract_token_claims(&access_token);
		let events = [PlaybackEvent {
			track_id: 987654321,
			duration_secs: 185,
			end_ts_ms: 1_700_000_185_000,
			quality: "HI_RES_LOSSLESS".into(),
			audio_mode: "STEREO".into(),
		}];

		let form = build_batch_form(
			&events,
			"test-oauth-client",
			&access_token,
			&claims,
			1_700_000_186_000,
			&DeviceMetadata::default(),
		);
		assert_eq!(form.len(), 8);
		assert_eq!(form[1].0, "SendMessageBatchRequestEntry.1.MessageBody");
		assert_eq!(
			form[3],
			(
				"SendMessageBatchRequestEntry.1.MessageAttribute.1.Value.StringValue".into(),
				"playback_session".into()
			)
		);

		let body: Value = serde_json::from_str(&form[1].1).unwrap();
		assert_eq!(body["group"], "play_log");
		assert_eq!(body["version"], 2);
		assert_eq!(body["user"]["id"], 900100);
		assert_eq!(body["user"]["clientId"], 13110);
		assert_eq!(body["user"]["sessionId"], "session-uuid-1");
		assert_eq!(body["client"]["token"], "13110");
		assert_eq!(body["client"]["version"], "2.222.0");
		assert_eq!(body["client"]["platform"], "android");
		assert_eq!(body["payload"]["actualProductId"], "987654321");
		assert_eq!(body["payload"]["startTimestamp"], 1_700_000_000_000_i64);
		assert_eq!(body["payload"]["endTimestamp"], 1_700_000_185_000_i64);
		assert_eq!(body["payload"]["sourceType"], "ITEM");
		assert_eq!(body["payload"]["sourceId"], "987654321");

		let headers: Value = serde_json::from_str(&form[6].1).unwrap();
		assert_eq!(headers.as_object().unwrap().len(), 9);
		assert_eq!(headers["client-id"], "test-oauth-client");
		assert_eq!(headers["app-version"], "2.222.0");
		assert_eq!(headers["os-version"], "37");
		assert_eq!(headers["device-model"], "Pixel 11");
		assert_eq!(headers["device-vendor"], "Google");
		assert_eq!(headers["authorization"], access_token);
		assert_eq!(headers["requested-sent-timestamp"], "1700000186000");
	}

	#[test]
	fn test_event_batch_device_metadata_from_clients() {
		let clients = vec![
			UserClient {
				id: Some(1),
				name: Some("SM-S928B".into()),
				last_login: Some("2026-10-01T00:00:00Z".into()),
			},
			UserClient {
				id: Some(2),
				name: Some("Pixel 10 Pro".into()),
				last_login: Some("2026-11-01T00:00:00Z".into()),
			},
			UserClient {
				id: Some(3),
				name: Some("iPhone 16 Pro".into()),
				last_login: Some("2026-12-01T00:00:00Z".into()),
			},
			UserClient {
				id: Some(4),
				name: Some("Firefox".into()),
				last_login: Some("2026-12-05T00:00:00Z".into()),
			},
		];

		let matched = device_metadata_from_clients(&clients, Some(1));
		assert_eq!(matched.model, "SM-S928B");
		assert_eq!(matched.vendor, "samsung");

		let latest_android = device_metadata_from_clients(&clients, Some(3));
		assert_eq!(latest_android.model, "Pixel 10 Pro");
		assert_eq!(latest_android.vendor, "Google");

		let non_android_only = vec![
			UserClient {
				id: Some(3),
				name: Some("iPhone 16 Pro".into()),
				last_login: Some("2026-12-01T00:00:00Z".into()),
			},
			UserClient {
				id: Some(4),
				name: Some("TIDAL Web".into()),
				last_login: Some("2026-12-05T00:00:00Z".into()),
			},
		];
		assert_eq!(
			device_metadata_from_clients(&non_android_only, Some(3)),
			DeviceMetadata::default()
		);
	}
}
