use std::time::Duration;

use bytes::Bytes;

use super::upstream::fetch_upstream_once;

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
	value.len() == 36
		&& value.chars().filter(|c| *c == '-').count() == 4
		&& uuid::Uuid::parse_str(value).is_ok()
}

fn is_valid_collage_segment(value: &str) -> bool {
	!value.is_empty()
		&& value
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'-')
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
		return Some(parsed.to_string());
	}

	if is_valid_tidal_uuid(reference) {
		return Some(format!(
			"https://resources.tidal.com/images/{}/{}",
			reference.replace('-', "/"),
			size.filename()
		));
	}

	if let Some(stripped) = reference.strip_prefix("COLLAGE:")
		&& let Some(first) = stripped.split(',').next()
		&& is_valid_collage_segment(first)
	{
		return Some(format!(
			"https://resources.tidal.com/images/{}/{}",
			first.replace('-', "/"),
			size.filename()
		));
	}

	None
}

pub async fn fetch_cover_art(
	client: &reqwest::Client,
	cover_ref: &str,
	size: CoverArtSize,
) -> Option<Bytes> {
	let url = resolve_tidal_cover_art_url(cover_ref, size)?;
	fetch_upstream_once(client, &url, None, Duration::from_secs(3))
		.await
		.ok()
		.map(|res| res.bytes)
}

#[cfg(test)]
mod tests {
	use super::*;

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
		] {
			assert_eq!(resolve_tidal_cover_art_url(bad, CoverArtSize::Medium), None);
		}
	}
}
