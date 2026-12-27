use std::sync::LazyLock;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use moka::future::Cache;

const COVER_ART_CACHE_MAX_BYTES: u64 = 8 * 1024 * 1024;
const COVER_ART_MAX_CACHED_BYTES: usize = 2 * 1024 * 1024;
const COVER_ART_MAX_FETCH_BYTES: usize = 16 * 1024 * 1024;
const COVER_ART_CACHE_TTL: Duration = Duration::from_secs(600);
const COVER_ART_CACHE_TTI: Duration = Duration::from_secs(300);
const TIDAL_IMAGES_PREFIX: &str = "https://resources.tidal.com/images/";

static COVER_ART_CACHE: LazyLock<Cache<String, Bytes>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(COVER_ART_CACHE_MAX_BYTES)
		.weigher(|key: &String, value: &Bytes| -> u32 {
			key.len()
				.saturating_add(value.len())
				.try_into()
				.unwrap_or(u32::MAX)
		})
		.time_to_live(COVER_ART_CACHE_TTL)
		.time_to_idle(COVER_ART_CACHE_TTI)
		.build()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoverArtSize {
	Thumbnail,
	Small,
	#[default]
	Medium,
	Large,
	Origin,
}

impl CoverArtSize {
	pub fn filename(self) -> &'static str {
		match self {
			Self::Thumbnail => "160x160.jpg",
			Self::Small => "320x320.jpg",
			Self::Medium => "750x750.jpg",
			Self::Large => "1280x1280.jpg",
			Self::Origin => "origin.jpg",
		}
	}
}

fn is_valid_tidal_uuid(value: &str) -> bool {
	let bytes = value.as_bytes();
	if bytes.len() != 36 {
		return false;
	}
	for (idx, &b) in bytes.iter().enumerate() {
		if matches!(idx, 8 | 13 | 18 | 23) {
			if b != b'-' {
				return false;
			}
		} else if !b.is_ascii_hexdigit() {
			return false;
		}
	}
	true
}

fn is_valid_collage_segment(value: &str) -> bool {
	!value.is_empty()
		&& value
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn format_tidal_image_url(segment: &str, filename: &str) -> String {
	let mut url =
		String::with_capacity(TIDAL_IMAGES_PREFIX.len() + segment.len() + 1 + filename.len());
	url.push_str(TIDAL_IMAGES_PREFIX);
	for b in segment.bytes() {
		url.push(if b == b'-' { '/' } else { b as char });
	}
	url.push('/');
	url.push_str(filename);
	url
}

pub fn resolve_tidal_cover_art_url(reference: &str, size: CoverArtSize) -> Option<String> {
	if reference.contains("://") {
		let parsed = reqwest::Url::parse(reference).ok()?;
		if !matches!(parsed.scheme(), "http" | "https") {
			return None;
		}
		if !parsed.username().is_empty() || parsed.password().is_some() {
			return None;
		}
		let host = parsed.host_str()?;
		if !host.eq_ignore_ascii_case("resources.tidal.com")
			&& !host.eq_ignore_ascii_case("images.tidal.com")
		{
			return None;
		}
		return Some(String::from(parsed));
	}

	if is_valid_tidal_uuid(reference) {
		return Some(format_tidal_image_url(reference, size.filename()));
	}

	if let Some(stripped) = reference.strip_prefix("COLLAGE:")
		&& let Some(first) = stripped.split(',').next()
		&& is_valid_collage_segment(first)
	{
		return Some(format_tidal_image_url(first, size.filename()));
	}

	None
}

pub async fn fetch_cover_art(
	client: &reqwest::Client,
	cover_ref: &str,
	size: CoverArtSize,
) -> Option<Bytes> {
	let url = resolve_tidal_cover_art_url(cover_ref, size)?;
	fetch_cover_url(client, &url).await
}

enum UncachedCover {
	Unavailable,
	Large(Bytes),
}

async fn fetch_cover_url(client: &reqwest::Client, url: &str) -> Option<Bytes> {
	let result = COVER_ART_CACHE
		.try_get_with_by_ref(url, async {
			let bytes = read_cover(client, url, COVER_ART_MAX_FETCH_BYTES)
				.await
				.filter(|bytes| !bytes.is_empty())
				.ok_or(UncachedCover::Unavailable)?;
			if bytes.len() > COVER_ART_MAX_CACHED_BYTES {
				return Err(UncachedCover::Large(bytes));
			}
			Ok(bytes)
		})
		.await;
	match result {
		Ok(bytes) => Some(bytes),
		Err(miss) => match miss.as_ref() {
			UncachedCover::Unavailable => None,
			UncachedCover::Large(bytes) => Some(bytes.clone()),
		},
	}
}

async fn read_cover(client: &reqwest::Client, url: &str, limit: usize) -> Option<Bytes> {
	let mut response = client
		.get(url)
		.timeout(Duration::from_secs(3))
		.send()
		.await
		.ok()?;
	if response.status() != reqwest::StatusCode::OK {
		return None;
	}
	if let Some(length) = response.content_length() {
		if length > limit as u64 {
			return None;
		}
		return response
			.bytes()
			.await
			.ok()
			.filter(|bytes| bytes.len() as u64 == length);
	}
	let first = response.chunk().await.ok()??;
	if first.len() > limit {
		return None;
	}
	let Some(next) = response.chunk().await.ok()? else {
		return Some(first);
	};
	if next.len() > limit - first.len() {
		return None;
	}
	let mut bytes = BytesMut::with_capacity(first.len() + next.len());
	bytes.extend_from_slice(&first);
	bytes.extend_from_slice(&next);
	while let Some(next) = response.chunk().await.ok()? {
		if next.len() > limit - bytes.len() {
			return None;
		}
		bytes.extend_from_slice(&next);
	}
	Some(bytes.freeze())
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	use tokio::net::TcpListener;

	async fn fixture(response: &'static [u8]) -> (String, tokio::task::JoinHandle<()>) {
		let listener = TcpListener::bind("127.0.0.1:0")
			.await
			.expect("bind fixture");
		let url = format!("http://{}/cover", listener.local_addr().expect("address"));
		let server = tokio::spawn(async move {
			let (mut client, _) = listener.accept().await.expect("fixture connection");
			drop(listener);
			let mut buf = [0; 1024];
			let size = client.read(&mut buf).await.expect("fixture request");
			assert!(size > 0);
			client.write_all(response).await.expect("fixture response");
			let _ = client.read(&mut buf).await;
		});
		(url, server)
	}

	#[tokio::test]
	async fn cover_rejects_oversize_responses_before_the_body_finishes() {
		let client = reqwest::Client::builder()
			.no_proxy()
			.build()
			.expect("client");
		for response in [
			b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n".as_slice(),
			b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n12345\r\n4\r\n6789\r\n",
		] {
			let (url, server) = fixture(response).await;
			let result = tokio::time::timeout(Duration::from_secs(1), read_cover(&client, &url, 8))
				.await
				.expect("stop at the limit without waiting for the last byte");
			assert!(result.is_none());
			server.abort();
		}
	}

	#[tokio::test]
	async fn cover_accepts_chunked_response_at_the_limit() {
		let client = reqwest::Client::builder()
			.no_proxy()
			.build()
			.expect("client");
		let (url, server) = fixture(
			b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
			  2\r\n12\r\n2\r\n34\r\n4\r\n5678\r\n0\r\n\r\n",
		)
		.await;
		let bytes = read_cover(&client, &url, 8).await.expect("chunked cover");
		assert_eq!(bytes.as_ref(), b"12345678");
		server.abort();
	}

	#[tokio::test]
	async fn cover_coalesces_concurrent_misses_and_reuses_cached_bytes() {
		let client = reqwest::Client::builder()
			.no_proxy()
			.build()
			.expect("client");
		let (url, server) = fixture(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\ncover").await;
		let (a, b) = tokio::join!(
			fetch_cover_url(&client, &url),
			fetch_cover_url(&client, &url)
		);
		server.abort();
		let first = a.expect("first");
		assert_eq!(first.as_ref(), b"cover");
		assert_eq!(first.as_ptr(), b.expect("second").as_ptr());
		let hit = fetch_cover_url(&client, &url).await.expect("cached");
		assert_eq!(first.as_ptr(), hit.as_ptr());
		COVER_ART_CACHE.invalidate(url.as_str()).await;
	}

	#[test]
	fn test_resolve_cover_art_sizes() {
		let uuid = "12345678-1234-1234-1234-1234567890ab";
		assert_eq!(
			resolve_tidal_cover_art_url(uuid, CoverArtSize::Thumbnail).as_deref(),
			Some(
				"https://resources.tidal.com/images/12345678/1234/1234/1234/1234567890ab/160x160.jpg"
			)
		);
		assert_eq!(
			resolve_tidal_cover_art_url(uuid, CoverArtSize::Small).as_deref(),
			Some(
				"https://resources.tidal.com/images/12345678/1234/1234/1234/1234567890ab/320x320.jpg"
			)
		);
		assert_eq!(
			resolve_tidal_cover_art_url(uuid, CoverArtSize::Medium).as_deref(),
			Some(
				"https://resources.tidal.com/images/12345678/1234/1234/1234/1234567890ab/750x750.jpg"
			)
		);
		assert_eq!(
			resolve_tidal_cover_art_url(uuid, CoverArtSize::Large).as_deref(),
			Some(
				"https://resources.tidal.com/images/12345678/1234/1234/1234/1234567890ab/1280x1280.jpg"
			)
		);
		assert_eq!(
			resolve_tidal_cover_art_url(uuid, CoverArtSize::Origin).as_deref(),
			Some(
				"https://resources.tidal.com/images/12345678/1234/1234/1234/1234567890ab/origin.jpg"
			)
		);
	}

	#[test]
	fn test_resolve_cover_art_collage_and_cdn_and_rejections() {
		assert_eq!(
			resolve_tidal_cover_art_url(
				"COLLAGE:aaaa-bbbb-cccc,dddd-eeee-ffff",
				CoverArtSize::Large
			)
			.as_deref(),
			Some("https://resources.tidal.com/images/aaaa/bbbb/cccc/1280x1280.jpg")
		);
		for url in [
			"https://resources.tidal.com/images/aaaa/bbbb/cccc/750x750.jpg",
			"https://images.tidal.com/0/AABBCC/aaaabbbbcccc",
		] {
			assert_eq!(
				resolve_tidal_cover_art_url(url, CoverArtSize::Origin).as_deref(),
				Some(url)
			);
		}
		for bad in [
			"http://example.com/cover.png",
			"https://evil.example/resources.tidal.com/cover.jpg",
			"https://resources.tidal.com.evil.example/cover.jpg",
			"https://user@resources.tidal.com/images/a.jpg",
			"ftp://resources.tidal.com/images/a.jpg",
			"javascript:alert(1)",
			"COLLAGE:../../etc/passwd",
			"12345678-1234-1234-1234-1234567890ag",
			"1234567-12345-1234-1234-1234567890ab",
		] {
			assert_eq!(resolve_tidal_cover_art_url(bad, CoverArtSize::Medium), None);
		}
		assert_eq!(
			resolve_tidal_cover_art_url(
				"12345678-ABCD-ef01-2345-6789abcdef01",
				CoverArtSize::Small
			)
			.as_deref(),
			Some(
				"https://resources.tidal.com/images/12345678/ABCD/ef01/2345/6789abcdef01/320x320.jpg"
			)
		);
	}
}
