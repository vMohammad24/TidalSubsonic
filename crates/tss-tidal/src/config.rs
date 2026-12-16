use std::env;
use std::fmt;

pub const API_URL: &str = "https://api.tidal.com/v1";
pub const API_V2_URL: &str = "https://api.tidal.com/v2";
pub const OPENAPI_V2_URL: &str = "https://openapi.tidal.com/v2";
pub const DESKTOP_V1_URL: &str = "https://desktop.tidal.com/v1/";
pub const DESKTOP_V2_URL: &str = "https://desktop.tidal.com/v2/";
pub const AUTH_URL: &str = "https://auth.tidal.com/v1/oauth2";
pub const TIDAL_VERSION: &str = "2025.5.6";
pub const CLIENT_USER_AGENT: &str = concat!(
	"Mozilla/5.0 (Windows NT 10.0; WOW64) AppleWebKit/537.36 ",
	"(KHTML, like Gecko) TIDAL/9999.9999.9999 Chrome/126.0.6478.127 ",
	"Electron/31.2.1 Safari/537.36"
);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Missing env vars: {missing:?}")]
pub struct CredentialsError {
	pub missing: Vec<&'static str>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct TidalCredentials {
	pub api_token: String,
	pub client_id: String,
	pub client_secret: String,
}

impl fmt::Debug for TidalCredentials {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("TidalCredentials")
			.field("api_token", &"<redacted>")
			.field("client_id", &self.client_id)
			.field("client_secret", &"<redacted>")
			.finish()
	}
}

fn read_non_empty_env(key: &'static str) -> Result<String, CredentialsError> {
	env::var(key)
		.ok()
		.and_then(|value| {
			let trimmed = value.trim();
			if trimmed.is_empty() {
				None
			} else if trimmed.len() == value.len() {
				Some(value)
			} else {
				Some(trimmed.to_string())
			}
		})
		.ok_or_else(|| CredentialsError { missing: vec![key] })
}

pub fn api_token_from_env() -> Result<String, CredentialsError> {
	read_non_empty_env("TIDAL_API_TOKEN")
}

pub fn client_id_from_env() -> Result<String, CredentialsError> {
	read_non_empty_env("TIDAL_CLIENT_ID")
}

pub fn client_secret_from_env() -> Result<String, CredentialsError> {
	read_non_empty_env("TIDAL_CLIENT_SECRET")
}

impl TidalCredentials {
	pub fn new(
		api_token: impl Into<String>,
		client_id: impl Into<String>,
		client_secret: impl Into<String>,
	) -> Self {
		Self {
			api_token: api_token.into(),
			client_id: client_id.into(),
			client_secret: client_secret.into(),
		}
	}

	pub fn from_env() -> Result<Self, CredentialsError> {
		let api_token = api_token_from_env();
		let client_id = client_id_from_env();
		let client_secret = client_secret_from_env();

		let mut missing = Vec::new();
		if api_token.is_err() {
			missing.push("TIDAL_API_TOKEN");
		}
		if client_id.is_err() {
			missing.push("TIDAL_CLIENT_ID");
		}
		if client_secret.is_err() {
			missing.push("TIDAL_CLIENT_SECRET");
		}

		match (api_token, client_id, client_secret) {
			(Ok(api_token), Ok(client_id), Ok(client_secret)) => Ok(Self {
				api_token,
				client_id,
				client_secret,
			}),
			_ => Err(CredentialsError { missing }),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_tidal_credentials_from_env() {
		dotenvy::dotenv().ok();
		let result = TidalCredentials::from_env();
		let has_all_vars = api_token_from_env().is_ok()
			&& client_id_from_env().is_ok()
			&& client_secret_from_env().is_ok();

		if has_all_vars {
			assert!(result.is_ok(), "Expected valid credentials from env");
			let creds = result.unwrap();
			assert!(!creds.api_token.is_empty());
			assert!(!creds.client_id.is_empty());
			assert!(!creds.client_secret.is_empty());
		} else {
			assert!(result.is_err(), "Expected error when env vars are missing");
			let err_msg = result.unwrap_err().to_string();
			assert!(err_msg.contains("Missing env vars"));
		}
	}

	#[test]
	fn test_tidal_credentials_debug_redacts_secrets() {
		let creds = TidalCredentials::new("secret-api-token", "public-client-id", "secret-val");
		let debug_output = format!("{creds:?}");
		assert!(debug_output.contains("public-client-id"));
		assert!(!debug_output.contains("secret-api-token"));
		assert!(!debug_output.contains("secret-val"));
	}
}
