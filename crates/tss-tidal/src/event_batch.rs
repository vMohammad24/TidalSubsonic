use crate::stack_buf::IntBuf;
use base64::Engine;
use moka::Expiry;
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::{Arc, LazyLock};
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
	pub metadata: Arc<DeviceMetadata>,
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

pub(crate) static DEFAULT_DEVICE_METADATA: LazyLock<Arc<DeviceMetadata>> =
	LazyLock::new(|| Arc::new(DeviceMetadata::default()));

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeviceMetadata {
	pub model: Cow<'static, str>,
	pub vendor: &'static str,
}

impl Default for DeviceMetadata {
	fn default() -> Self {
		Self {
			model: Cow::Borrowed(FALLBACK_DEVICE_MODEL),
			vendor: FALLBACK_DEVICE_VENDOR,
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
	pub(crate) fn as_slice(&self) -> &[UserClient] {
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

#[inline]
fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
	value
		.get(..prefix.len())
		.is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn android_vendor(model: &str) -> Option<&'static str> {
	if starts_with_ignore_ascii_case(model, "pixel")
		|| starts_with_ignore_ascii_case(model, "google")
	{
		Some("Google")
	} else if starts_with_ignore_ascii_case(model, "sm-")
		|| starts_with_ignore_ascii_case(model, "samsung")
		|| starts_with_ignore_ascii_case(model, "galaxy")
	{
		Some("samsung")
	} else if starts_with_ignore_ascii_case(model, "oneplus") {
		Some("OnePlus")
	} else if starts_with_ignore_ascii_case(model, "xiaomi")
		|| starts_with_ignore_ascii_case(model, "redmi")
		|| starts_with_ignore_ascii_case(model, "poco")
	{
		Some("Xiaomi")
	} else if starts_with_ignore_ascii_case(model, "motorola")
		|| starts_with_ignore_ascii_case(model, "moto")
	{
		Some("motorola")
	} else if starts_with_ignore_ascii_case(model, "nothing") {
		Some("Nothing")
	} else if starts_with_ignore_ascii_case(model, "sony")
		|| starts_with_ignore_ascii_case(model, "xperia")
	{
		Some("Sony")
	} else if starts_with_ignore_ascii_case(model, "asus")
		|| starts_with_ignore_ascii_case(model, "rog phone")
		|| starts_with_ignore_ascii_case(model, "zenfone")
	{
		Some("asus")
	} else if starts_with_ignore_ascii_case(model, "oppo") {
		Some("OPPO")
	} else if starts_with_ignore_ascii_case(model, "vivo") {
		Some("vivo")
	} else if starts_with_ignore_ascii_case(model, "huawei") {
		Some("HUAWEI")
	} else if starts_with_ignore_ascii_case(model, "honor") {
		Some("HONOR")
	} else if starts_with_ignore_ascii_case(model, "realme") {
		Some("realme")
	} else if starts_with_ignore_ascii_case(model, "nokia") {
		Some("HMD Global")
	} else if starts_with_ignore_ascii_case(model, "fairphone") {
		Some("Fairphone")
	} else {
		None
	}
}

pub(crate) fn device_metadata_from_clients(
	clients: &[UserClient],
	client_id: Option<u64>,
) -> DeviceMetadata {
	let mut best_fallback: Option<(&UserClient, &str, &'static str)> = None;

	for client in clients {
		let Some(model) = client.name.as_deref().map(str::trim) else {
			continue;
		};
		let Some(vendor) = android_vendor(model) else {
			continue;
		};

		if client_id.is_some() && client.id == client_id {
			return DeviceMetadata {
				vendor,
				model: Cow::Owned(model.to_string()),
			};
		}

		let replace = match best_fallback {
			None => true,
			Some((prev, _, _)) => client.last_login.as_deref() > prev.last_login.as_deref(),
		};
		if replace {
			best_fallback = Some((client, model, vendor));
		}
	}

	match best_fallback {
		Some((_, model, vendor)) => DeviceMetadata {
			vendor,
			model: Cow::Owned(model.to_string()),
		},
		None => DeviceMetadata::default(),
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
enum ClaimU64<'a> {
	Num(u64),
	Str(Cow<'a, str>),
}

impl ClaimU64<'_> {
	fn into_u64(self) -> Option<u64> {
		match self {
			Self::Num(n) => Some(n),
			Self::Str(s) => s.parse().ok(),
		}
	}
}

#[derive(Deserialize)]
struct RawJwtClaims<'a> {
	#[serde(borrow)]
	uid: Option<ClaimU64<'a>>,
	#[serde(borrow)]
	cid: Option<ClaimU64<'a>>,
	sid: Option<String>,
}

pub(crate) fn extract_token_claims(access_token: &str) -> TokenClaims {
	let Some(payload_b64) = access_token.split('.').nth(1) else {
		tracing::debug!("Event batch access token missing JWT payload segment");
		return TokenClaims::default();
	};

	const STACK_DECODE_CAP: usize = 1024;
	let mut stack_buf = [0u8; STACK_DECODE_CAP];
	let heap_buf: Vec<u8>;

	let payload_slice: &[u8] = if base64::decoded_len_estimate(payload_b64.len())
		<= STACK_DECODE_CAP
	{
		let decoded_len = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode_slice(payload_b64, &mut stack_buf)
			.or_else(|_| {
				base64::engine::general_purpose::URL_SAFE.decode_slice(payload_b64, &mut stack_buf)
			});
		match decoded_len {
			Ok(len) => &stack_buf[..len],
			Err(_) => {
				tracing::debug!("Failed to base64-decode event batch JWT payload");
				return TokenClaims::default();
			}
		}
	} else {
		let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(payload_b64)
			.or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
		else {
			tracing::debug!("Failed to base64-decode event batch JWT payload");
			return TokenClaims::default();
		};
		heap_buf = bytes;
		&heap_buf
	};

	let Ok(raw) = serde_json::from_slice::<RawJwtClaims<'_>>(payload_slice) else {
		tracing::debug!("Failed to parse event batch JWT payload as JSON");
		return TokenClaims::default();
	};

	TokenClaims {
		uid: raw.uid.and_then(ClaimU64::into_u64),
		cid: raw.cid.and_then(ClaimU64::into_u64),
		sid: raw.sid,
	}
}

#[derive(Serialize)]
struct BatchHeaders<'a> {
	#[serde(rename = "client-id")]
	client_id: &'a str,
	#[serde(rename = "app-version")]
	app_version: &'static str,
	#[serde(rename = "os-name")]
	os_name: &'static str,
	#[serde(rename = "os-version")]
	os_version: &'static str,
	#[serde(rename = "device-model")]
	device_model: &'a str,
	#[serde(rename = "device-vendor")]
	device_vendor: &'static str,
	#[serde(rename = "consent-category")]
	consent_category: &'static str,
	#[serde(rename = "requested-sent-timestamp")]
	requested_sent_timestamp: &'a str,
	authorization: &'a str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum BatchUserId {
	Uid(u64),
	Missing(i8),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchEventUser<'a> {
	id: BatchUserId,
	client_id: Option<u64>,
	session_id: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchEventClient<'a> {
	token: &'a str,
	device_type: &'static str,
	version: &'static str,
	platform: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchEventPayload<'a> {
	playback_session_id: &'a str,
	is_post_paywall: bool,
	product_type: &'static str,
	requested_product_id: &'a str,
	actual_product_id: &'a str,
	actual_asset_presentation: &'static str,
	actual_audio_mode: &'a str,
	actual_quality: &'a str,
	start_timestamp: i64,
	end_timestamp: i64,
	start_asset_position: f64,
	end_asset_position: f64,
	actions: [(); 0],
	source_type: &'static str,
	source_id: &'a str,
}

#[derive(Serialize)]
struct BatchEventBody<'a> {
	group: &'static str,
	version: u8,
	ts: i64,
	uuid: &'a str,
	user: BatchEventUser<'a>,
	client: BatchEventClient<'a>,
	payload: BatchEventPayload<'a>,
}

macro_rules! entry_key_set {
	($n:literal) => {
		[
			concat!("SendMessageBatchRequestEntry.", $n, ".Id"),
			concat!("SendMessageBatchRequestEntry.", $n, ".MessageBody"),
			concat!(
				"SendMessageBatchRequestEntry.",
				$n,
				".MessageAttribute.1.Name"
			),
			concat!(
				"SendMessageBatchRequestEntry.",
				$n,
				".MessageAttribute.1.Value.StringValue"
			),
			concat!(
				"SendMessageBatchRequestEntry.",
				$n,
				".MessageAttribute.1.Value.DataType"
			),
			concat!(
				"SendMessageBatchRequestEntry.",
				$n,
				".MessageAttribute.2.Name"
			),
			concat!(
				"SendMessageBatchRequestEntry.",
				$n,
				".MessageAttribute.2.Value.StringValue"
			),
			concat!(
				"SendMessageBatchRequestEntry.",
				$n,
				".MessageAttribute.2.Value.DataType"
			),
		]
	};
}

const STATIC_ENTRY_KEYS: [[&str; 8]; MAX_EVENTS_PER_BATCH] = [
	entry_key_set!(1),
	entry_key_set!(2),
	entry_key_set!(3),
	entry_key_set!(4),
	entry_key_set!(5),
	entry_key_set!(6),
	entry_key_set!(7),
	entry_key_set!(8),
	entry_key_set!(9),
	entry_key_set!(10),
];

struct BatchFormEntry {
	id: [u8; 36],
	body_json: String,
}

pub(crate) struct BatchForm {
	headers_json: String,
	entries: Vec<BatchFormEntry>,
}

impl BatchForm {
	pub(crate) fn as_pairs(&self) -> Vec<(Cow<'static, str>, Cow<'_, str>)> {
		let mut pairs = Vec::with_capacity(self.entries.len() * 8);
		for (idx, entry) in self.entries.iter().enumerate() {
			let id_str = std::str::from_utf8(&entry.id).unwrap_or("");
			if let Some(keys) = STATIC_ENTRY_KEYS.get(idx) {
				pairs.extend([
					(Cow::Borrowed(keys[0]), Cow::Borrowed(id_str)),
					(
						Cow::Borrowed(keys[1]),
						Cow::Borrowed(entry.body_json.as_str()),
					),
					(Cow::Borrowed(keys[2]), Cow::Borrowed("Name")),
					(Cow::Borrowed(keys[3]), Cow::Borrowed("playback_session")),
					(Cow::Borrowed(keys[4]), Cow::Borrowed("String")),
					(Cow::Borrowed(keys[5]), Cow::Borrowed("Headers")),
					(
						Cow::Borrowed(keys[6]),
						Cow::Borrowed(self.headers_json.as_str()),
					),
					(Cow::Borrowed(keys[7]), Cow::Borrowed("String")),
				]);
			} else {
				let n = idx + 1;
				pairs.extend([
					(
						Cow::Owned(format!("SendMessageBatchRequestEntry.{n}.Id")),
						Cow::Borrowed(id_str),
					),
					(
						Cow::Owned(format!("SendMessageBatchRequestEntry.{n}.MessageBody")),
						Cow::Borrowed(entry.body_json.as_str()),
					),
					(
						Cow::Owned(format!(
							"SendMessageBatchRequestEntry.{n}.MessageAttribute.1.Name"
						)),
						Cow::Borrowed("Name"),
					),
					(
						Cow::Owned(format!(
							"SendMessageBatchRequestEntry.{n}.MessageAttribute.1.Value.StringValue"
						)),
						Cow::Borrowed("playback_session"),
					),
					(
						Cow::Owned(format!(
							"SendMessageBatchRequestEntry.{n}.MessageAttribute.1.Value.DataType"
						)),
						Cow::Borrowed("String"),
					),
					(
						Cow::Owned(format!(
							"SendMessageBatchRequestEntry.{n}.MessageAttribute.2.Name"
						)),
						Cow::Borrowed("Headers"),
					),
					(
						Cow::Owned(format!(
							"SendMessageBatchRequestEntry.{n}.MessageAttribute.2.Value.StringValue"
						)),
						Cow::Borrowed(self.headers_json.as_str()),
					),
					(
						Cow::Owned(format!(
							"SendMessageBatchRequestEntry.{n}.MessageAttribute.2.Value.DataType"
						)),
						Cow::Borrowed("String"),
					),
				]);
			}
		}
		pairs
	}
}

pub(crate) fn build_batch_form(
	events: &[PlaybackEvent],
	oauth_client_id: &str,
	access_token: &str,
	claims: &TokenClaims,
	now_ms: i64,
	device: &DeviceMetadata,
) -> BatchForm {
	let mut ts_buf = IntBuf::new();
	let now_ms_str = ts_buf.format_i64(now_ms);
	let headers = BatchHeaders {
		client_id: oauth_client_id,
		app_version: APP_VERSION,
		os_name: "Android",
		os_version: ANDROID_API_LEVEL,
		device_model: device.model.as_ref(),
		device_vendor: device.vendor,
		consent_category: "NECESSARY",
		requested_sent_timestamp: now_ms_str,
		authorization: access_token,
	};
	let headers_json = serde_json::to_string(&headers).unwrap_or_default();

	let session_id = claims.sid.as_deref().unwrap_or("");
	let mut cid_buf = IntBuf::new();
	let client_token = claims.cid.map_or("", |c| cid_buf.format_u64(c));

	let mut entries = Vec::with_capacity(events.len());
	let mut track_id_buf = IntBuf::new();
	let mut event_uuid_buf = uuid::Uuid::encode_buffer();
	let mut playback_uuid_buf = uuid::Uuid::encode_buffer();

	for ev in events {
		let duration_secs = ev.duration_secs.max(0);
		let start_ts_ms = ev.end_ts_ms - duration_secs * 1000;
		let track_id = track_id_buf.format_i64(ev.track_id);
		let event_uuid = uuid::Uuid::new_v4()
			.hyphenated()
			.encode_lower(&mut event_uuid_buf);
		let playback_uuid = uuid::Uuid::new_v4()
			.hyphenated()
			.encode_lower(&mut playback_uuid_buf);

		let body = BatchEventBody {
			group: "play_log",
			version: 2,
			ts: ev.end_ts_ms,
			uuid: event_uuid,
			user: BatchEventUser {
				id: claims
					.uid
					.map_or(BatchUserId::Missing(-1), BatchUserId::Uid),
				client_id: claims.cid,
				session_id,
			},
			client: BatchEventClient {
				token: client_token,
				device_type: "mobile",
				version: APP_VERSION,
				platform: "android",
			},
			payload: BatchEventPayload {
				playback_session_id: playback_uuid,
				is_post_paywall: true,
				product_type: "TRACK",
				requested_product_id: track_id,
				actual_product_id: track_id,
				actual_asset_presentation: "FULL",
				actual_audio_mode: ev.audio_mode.as_str(),
				actual_quality: ev.quality.as_str(),
				start_timestamp: start_ts_ms,
				end_timestamp: ev.end_ts_ms,
				start_asset_position: 0.0,
				end_asset_position: duration_secs as f64,
				actions: [],
				source_type: "ITEM",
				source_id: track_id,
			},
		};
		let body_json = serde_json::to_string(&body).unwrap_or_default();

		let mut entry_id = [0u8; 36];
		let _ = uuid::Uuid::new_v4()
			.hyphenated()
			.encode_lower(&mut entry_id);

		entries.push(BatchFormEntry {
			id: entry_id,
			body_json,
		});
	}

	BatchForm {
		headers_json,
		entries,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::Value;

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

		let batch = build_batch_form(
			&events,
			"test-oauth-client",
			&access_token,
			&claims,
			1_700_000_186_000,
			&DeviceMetadata::default(),
		);
		let form = batch.as_pairs();
		assert_eq!(form.len(), 8);
		assert!(matches!(form[0].0, Cow::Borrowed(_)));
		assert!(matches!(form[6].1, Cow::Borrowed(_)));
		assert_eq!(form[1].0, "SendMessageBatchRequestEntry.1.MessageBody");
		assert_eq!(
			form[3],
			(
				Cow::Borrowed(
					"SendMessageBatchRequestEntry.1.MessageAttribute.1.Value.StringValue"
				),
				Cow::Borrowed("playback_session")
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
	fn test_event_batch_string_claims_and_missing_uid() {
		let encoded_claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.encode(r#"{"uid":"4242","cid":"777","sid":"sid-str"}"#);
		let claims = extract_token_claims(&format!("hdr.{encoded_claims}.sig"));
		assert_eq!(claims.uid, Some(4242));
		assert_eq!(claims.cid, Some(777));
		assert_eq!(claims.sid.as_deref(), Some("sid-str"));

		let events = [PlaybackEvent {
			track_id: 1,
			duration_secs: 10,
			end_ts_ms: 10_000,
			quality: "LOSSLESS".into(),
			audio_mode: "STEREO".into(),
		}];
		let batch = build_batch_form(
			&events,
			"cid",
			"tok",
			&TokenClaims::default(),
			10_500,
			&DeviceMetadata::default(),
		);
		let form = batch.as_pairs();
		let body: Value = serde_json::from_str(&form[1].1).unwrap();
		assert_eq!(body["user"]["id"], -1);
		assert!(body["user"]["clientId"].is_null());
		assert_eq!(body["user"]["sessionId"], "");
		assert_eq!(body["client"]["token"], "");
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
