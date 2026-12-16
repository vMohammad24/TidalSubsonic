use reqwest::Client;
use std::sync::LazyLock;
use std::time::Duration;

static HTTP_CLIENT: LazyLock<Client> = LazyLock::new(|| {
	let builder = Client::builder()
		.connect_timeout(Duration::from_secs(10))
		.timeout(Duration::from_secs(30))
		.pool_max_idle_per_host(16)
		.pool_idle_timeout(Duration::from_secs(60))
		.tcp_nodelay(true);

	#[cfg(debug_assertions)]
	let builder = builder.danger_accept_invalid_certs(true); // used for debugging

	builder.build().unwrap_or_default()
});

pub fn http_client() -> Client {
	HTTP_CLIENT.clone()
}

pub fn http_client_ref() -> &'static Client {
	&HTTP_CLIENT
}
