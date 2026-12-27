use std::sync::Arc;
use thiserror::Error;

#[cfg(feature = "actix-web")]
use actix_web::{HttpResponse, ResponseError, http::StatusCode};

#[derive(Error, Debug)]
pub enum TidalError {
	#[error("Authentication failed: {0}")]
	Authentication(String),

	#[error("Resource not found: {0} with ID {1}")]
	ResourceNotFound(String, String),

	#[error("API rate limit exceeded")]
	RateLimit,

	#[error("API rate limit exceeded, retry after {0} seconds")]
	RateLimitAfter(u64),

	#[error("Payment required to access this content")]
	PaymentRequired,

	#[error("Network or HTTP request error: {0}")]
	Http(#[from] reqwest::Error),

	#[error("Failed to parse or serialize data: {0}")]
	Parse(#[from] serde_json::Error),

	#[error("API request failed with status {0}: {1}")]
	ApiError(u16, String),

	#[error("An unexpected error occurred: {0}")]
	Unexpected(String),
}

impl TidalError {
	pub fn from_shared(error: Arc<Self>) -> Self {
		Arc::try_unwrap(error).unwrap_or_else(|error| match error.as_ref() {
			Self::Authentication(message) => Self::Authentication(message.clone()),
			Self::ResourceNotFound(kind, id) => Self::ResourceNotFound(kind.clone(), id.clone()),
			Self::RateLimit => Self::RateLimit,
			Self::RateLimitAfter(seconds) => Self::RateLimitAfter(*seconds),
			Self::PaymentRequired => Self::PaymentRequired,
			Self::ApiError(status, message) => Self::ApiError(*status, message.clone()),
			Self::Unexpected(message) => Self::Unexpected(message.clone()),
			Self::Http(_) | Self::Parse(_) => Self::Unexpected(error.to_string()),
		})
	}
}

#[cfg(feature = "actix-web")]
impl ResponseError for TidalError {
	fn status_code(&self) -> StatusCode {
		match self {
			TidalError::Authentication(_) => StatusCode::UNAUTHORIZED,
			TidalError::ResourceNotFound(_, _) => StatusCode::NOT_FOUND,
			TidalError::RateLimit | TidalError::RateLimitAfter(_) => StatusCode::TOO_MANY_REQUESTS,
			TidalError::PaymentRequired => StatusCode::PAYMENT_REQUIRED,
			TidalError::ApiError(code, _) => {
				StatusCode::from_u16(*code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
			}
			_ => StatusCode::INTERNAL_SERVER_ERROR,
		}
	}

	fn error_response(&self) -> HttpResponse {
		#[derive(serde::Serialize)]
		struct ErrorBody {
			error: String,
		}

		let mut response = HttpResponse::build(self.status_code());
		if let Self::RateLimitAfter(seconds) = self {
			response.insert_header((actix_web::http::header::RETRY_AFTER, seconds.to_string()));
		}
		response.json(ErrorBody {
			error: self.to_string(),
		})
	}
}

#[cfg(test)]
mod shared_tests {
	use super::*;

	#[test]
	fn shared_errors_keep_retry_information_and_unique_errors_keep_their_source() {
		let rate_limit = Arc::new(TidalError::RateLimitAfter(42));
		assert!(matches!(
			TidalError::from_shared(Arc::clone(&rate_limit)),
			TidalError::RateLimitAfter(42)
		));
		let invalid = serde_json::from_str::<bool>("?").expect_err("invalid JSON");
		assert!(matches!(
			TidalError::from_shared(Arc::new(TidalError::Parse(invalid))),
			TidalError::Parse(_)
		));
	}
}

#[cfg(all(test, feature = "actix-web"))]
mod tests {
	use super::*;

	#[test]
	fn test_tidal_error_status_codes() {
		assert_eq!(
			TidalError::Authentication("token expired".into()).status_code(),
			StatusCode::UNAUTHORIZED
		);
		assert_eq!(
			TidalError::ResourceNotFound("Track".into(), "123".into()).status_code(),
			StatusCode::NOT_FOUND
		);
		assert_eq!(
			TidalError::RateLimit.status_code(),
			StatusCode::TOO_MANY_REQUESTS
		);
		let response = TidalError::RateLimitAfter(73).error_response();
		assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
		assert_eq!(response.headers().get("retry-after").unwrap(), "73");
		assert_eq!(
			TidalError::PaymentRequired.status_code(),
			StatusCode::PAYMENT_REQUIRED
		);
		assert_eq!(
			TidalError::ApiError(503, "Service Unavailable".into()).status_code(),
			StatusCode::SERVICE_UNAVAILABLE
		);
	}
}
