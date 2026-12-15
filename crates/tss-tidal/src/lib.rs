pub mod api;
pub mod config;
pub mod error;
pub mod event_batch;
pub mod favorites;
pub mod http_client;
#[cfg(feature = "media")]
pub mod media;
pub mod models;
pub mod observability;
pub mod session;

pub mod tidal {
	#[cfg(feature = "media")]
	pub use crate::media;
	pub use crate::{api, config, error, event_batch, favorites, models, observability, session};
}
mod util {
	pub use crate::http_client::http_client;
}
