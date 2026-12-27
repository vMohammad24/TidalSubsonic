use crate::tidal::error::TidalError;
use std::sync::Arc;
use thiserror::Error;

#[allow(dead_code)]
#[derive(Error, Debug)]
pub enum AppError {
	#[error("Tidal API error: {0}")]
	Tidal(#[from] Arc<TidalError>),

	#[error("Database error: {0}")]
	Database(#[from] sqlx::Error),

	#[error("Not found: {0}")]
	NotFound(String),

	#[error("Bad request: {0}")]
	BadRequest(String),

	#[error("Authentication error: {0}")]
	Auth(String),

	#[error("Internal error: {0}")]
	Internal(String),
}

impl From<TidalError> for AppError {
	fn from(error: TidalError) -> Self {
		Self::Tidal(Arc::new(error))
	}
}

pub(crate) fn upstream_response(error: &TidalError) -> (i32, &'static str) {
	match error {
		TidalError::ResourceNotFound(..) | TidalError::ApiError(404, _) => (70, "Item not found"),
		TidalError::RateLimit | TidalError::RateLimitAfter(_) | TidalError::ApiError(429, _) => {
			(0, "Tidal rate limit exceeded")
		}
		_ => (0, "Upstream dependency failed"),
	}
}

impl AppError {
	pub fn into_subsonic_code_and_msg(self) -> (i32, std::borrow::Cow<'static, str>) {
		match self {
			AppError::Tidal(error) => {
				let (code, message) = upstream_response(&error);
				(code, message.into())
			}
			AppError::Database(e) => {
				tracing::error!("Database Error: {:?}", e);
				(0, "Internal server error".into())
			}
			AppError::NotFound(msg) => (70, msg.into()),
			AppError::BadRequest(msg) => (10, msg.into()),
			AppError::Auth(msg) => (40, msg.into()),
			AppError::Internal(msg) => (0, msg.into()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn upstream_errors_preserve_not_found_without_exposing_upstream_payloads() {
		for (upstream, expected) in [
			(
				TidalError::ResourceNotFound("track".into(), "hidden".into()),
				70,
			),
			(TidalError::ApiError(404, "hidden".into()), 70),
			(TidalError::ApiError(500, "hidden".into()), 0),
			(TidalError::RateLimitAfter(60), 0),
		] {
			let (code, message) = AppError::from(upstream).into_subsonic_code_and_msg();
			assert_eq!(code, expected);
			assert!(!message.contains("hidden"));
		}
	}

	#[test]
	fn test_app_error_subsonic_code_mapping() {
		let err = AppError::NotFound("Item not found".into());
		let (code, msg) = err.into_subsonic_code_and_msg();
		assert_eq!(code, 70);
		assert_eq!(msg, "Item not found");

		let err = AppError::BadRequest("Invalid query".into());
		let (code, msg) = err.into_subsonic_code_and_msg();
		assert_eq!(code, 10);
		assert_eq!(msg, "Invalid query");

		let err = AppError::Auth("Bad credentials".into());
		let (code, msg) = err.into_subsonic_code_and_msg();
		assert_eq!(code, 40);
		assert_eq!(msg, "Bad credentials");

		let err = AppError::Internal("System crash".into());
		let (code, msg) = err.into_subsonic_code_and_msg();
		assert_eq!(code, 0);
		assert_eq!(msg, "System crash");
	}
}
