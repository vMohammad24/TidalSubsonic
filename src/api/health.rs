use crate::db::DbManager;
use actix_web::{HttpResponse, Responder, web};

const HEALTHY_JSON: &str = r#"{"status":"healthy","database":"up"}"#;
const UNHEALTHY_JSON: &str = r#"{"status":"unhealthy","database":"down"}"#;

fn health_response(db_ok: bool) -> HttpResponse {
	if db_ok {
		HttpResponse::Ok()
			.content_type("application/json")
			.body(HEALTHY_JSON)
	} else {
		HttpResponse::ServiceUnavailable()
			.content_type("application/json")
			.body(UNHEALTHY_JSON)
	}
}

pub async fn health_check(db: web::Data<DbManager>) -> impl Responder {
	match sqlx::query("SELECT 1").execute(&db.pool).await {
		Ok(_) => health_response(true),
		Err(e) => {
			tracing::error!(error = %e, "Health check database failure");
			health_response(false)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::{body::to_bytes, http::StatusCode, test};
	use serde_json::json;
	use sqlx::postgres::PgPoolOptions;
	use std::time::Duration;

	#[actix_web::test]
	async fn test_health_response_formats_and_omits_error() {
		let healthy = health_response(true);
		assert_eq!(healthy.status(), StatusCode::OK);
		let healthy_body = to_bytes(healthy.into_body()).await.expect("read body");
		let healthy_json: serde_json::Value =
			serde_json::from_slice(&healthy_body).expect("parse json");
		assert_eq!(
			healthy_json,
			json!({ "status": "healthy", "database": "up" })
		);

		let unhealthy = health_response(false);
		assert_eq!(unhealthy.status(), StatusCode::SERVICE_UNAVAILABLE);
		let unhealthy_body = to_bytes(unhealthy.into_body()).await.expect("read body");
		let unhealthy_json: serde_json::Value =
			serde_json::from_slice(&unhealthy_body).expect("parse json");
		assert_eq!(
			unhealthy_json,
			json!({ "status": "unhealthy", "database": "down" })
		);
		assert!(unhealthy_json.get("error").is_none());
	}

	#[actix_web::test]
	async fn test_health_check_unhealthy_db_does_not_leak_error_details() {
		let pool = PgPoolOptions::new()
			.acquire_timeout(Duration::from_millis(50))
			.connect_lazy("postgres://user:super_secret_pw@127.0.0.1:1/nonexistent")
			.expect("build lazy pool");
		let app_data = web::Data::new(DbManager { pool });
		let resp = health_check(app_data)
			.await
			.respond_to(&test::TestRequest::get().uri("/health").to_http_request());

		assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
		let Ok(body) = to_bytes(resp.into_body()).await else {
			panic!("failed to read health check body");
		};
		let body_str = std::str::from_utf8(&body).expect("valid utf8");
		assert!(!body_str.contains("super_secret_pw"));
		assert!(!body_str.contains("127.0.0.1"));
		let parsed: serde_json::Value = serde_json::from_slice(&body).expect("parse json");
		assert_eq!(parsed, json!({ "status": "unhealthy", "database": "down" }));
		assert!(parsed.get("error").is_none());
	}

	#[actix_web::test]
	async fn test_health_check_endpoint() {
		dotenvy::dotenv().ok();
		let Ok(db_url) = std::env::var("DATABASE_URL") else {
			return;
		};
		let Ok(db) = DbManager::new(&db_url).await else {
			return;
		};

		let app_data = web::Data::new(db);
		let resp = health_check(app_data)
			.await
			.respond_to(&test::TestRequest::get().uri("/health").to_http_request());

		assert_eq!(resp.status(), StatusCode::OK);
	}
}
