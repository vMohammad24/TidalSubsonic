use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Album {
	pub id: i64,
	pub title: String,
	pub duration: Option<i64>,
	pub stream_ready: Option<bool>,
	pub stream_start_date: Option<String>,
	pub allow_streaming: Option<bool>,
	pub premium_streaming_only: Option<bool>,
	pub number_of_tracks: Option<i32>,
	pub number_of_videos: Option<i32>,
	pub number_of_volumes: Option<i32>,
	pub release_date: Option<String>,
	pub explicit: Option<bool>,
	pub cover: Option<String>,
	pub video_cover: Option<String>,
	pub artist: Option<Artist>,
	pub artists: Option<Vec<Artist>>,
	pub audio_quality: Option<String>,
	pub audio_modes: Option<Vec<String>>,
	#[serde(rename = "mediaMetadata")]
	pub media_metadata: Option<MediaMetadata>,
	pub copyright: Option<String>,
	pub upc: Option<String>,
	#[serde(rename = "type")]
	pub album_type: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Artist {
	pub id: i64,
	pub name: String,
	pub url: Option<String>,
	pub picture: Option<String>,
	pub popularity: Option<i32>,
	#[serde(rename = "artistTypes")]
	pub artist_types: Option<Vec<String>>,
	#[serde(rename = "selectedAlbumCoverFallback")]
	pub selected_album_cover_fallback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistBio {
	pub source: Option<String>,
	#[serde(rename = "lastUpdated")]
	pub last_updated: Option<String>,
	pub text: String,
	pub summary: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Track {
	pub id: i64,
	pub title: String,
	pub duration: i64,
	#[serde(rename = "trackNumber")]
	pub track_number: i32,
	#[serde(rename = "volumeNumber")]
	pub volume_number: i32,
	pub explicit: bool,
	#[serde(rename = "audioQuality")]
	pub audio_quality: Option<String>,
	pub artist: Artist,
	pub artists: Vec<Artist>,
	pub album: Album,
	pub url: String,
	#[serde(rename = "audioModes")]
	pub audio_modes: Option<Vec<String>>,
	#[serde(rename = "releaseDate")]
	pub release_date: Option<String>,
	#[serde(rename = "streamStartDate")]
	pub stream_start_date: Option<String>,
	#[serde(rename = "discNumber")]
	pub disc_number: Option<i32>,
	#[serde(rename = "mediaMetadata")]
	pub media_metadata: Option<MediaMetadata>,
	#[serde(rename = "replayGain")]
	pub replay_gain: Option<f64>,
	pub peak: Option<f64>,
	pub isrc: Option<String>,
	pub copyright: Option<String>,
	pub bpm: Option<f64>,
	pub version: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct MediaMetadata {
	pub tags: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Playlist {
	pub uuid: String,
	pub title: String,
	#[serde(rename = "numberOfTracks")]
	pub number_of_tracks: i32,
	pub duration: i64,
	pub description: Option<String>,
	pub creator: Option<Creator>,
	#[serde(rename = "image")]
	pub image: Option<String>,
	pub url: Option<String>,
	pub created: Option<String>,
	#[serde(rename = "lastUpdated")]
	pub last_updated: Option<String>,
	#[serde(rename = "squareImage")]
	pub square_image: Option<String>,
	#[serde(rename = "customImageUrl")]
	pub custom_image_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct JsonApiResource<A> {
	pub id: String,
	pub r#type: String,
	pub attributes: A,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct JsonApiResponse<A> {
	pub data: JsonApiResource<A>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct JsonApiDocument<A, I> {
	pub data: JsonApiResource<A>,
	pub included: Option<Vec<I>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistAttributesV2 {
	pub name: String,
	pub description: Option<String>,
	pub playlist_type: Option<String>,
	pub created: Option<String>,
	pub last_updated: Option<String>,
	pub duration: Option<String>,
	pub number_of_items: Option<i32>,
	pub number_of_followers: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ArtworkFileMeta {
	pub width: i32,
	pub height: i32,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ArtworkFile {
	pub href: String,
	pub meta: ArtworkFileMeta,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ArtworkAttrs {
	pub media_type: Option<String>,
	pub files: Option<Vec<ArtworkFile>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PlaylistDetail {
	pub id: String,
	pub name: String,
	pub description: Option<String>,
	pub song_count: i32,
	pub duration_secs: i64,
	pub cover_art: Option<String>,
	pub track_ids: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MixPlaylistInfo {
	pub id: String,
	pub name: String,
	pub description: Option<String>,
	pub cover_art: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MixEndpointResponse {
	pub included: Option<Vec<MixIncluded>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum MixIncluded {
	#[serde(rename = "playlists")]
	Playlist(MixPlaylistResource),
	#[serde(rename = "artworks")]
	Artwork {
		id: String,
		attributes: ArtworkAttrs,
	},
	#[serde(other)]
	Unknown,
}

#[derive(Debug, Deserialize)]
pub struct MixPlaylistResource {
	pub id: String,
	pub attributes: MixPlaylistAttrs,
	pub relationships: Option<MixPlaylistRelationships>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MixPlaylistAttrs {
	pub name: Option<String>,
	pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MixPlaylistRelationships {
	#[serde(rename = "coverArt")]
	pub cover_art: Option<MixCoverArtRelationship>,
}

#[derive(Debug, Deserialize)]
pub struct MixCoverArtRelationship {
	pub data: Option<Vec<MixCoverArtData>>,
}

#[derive(Debug, Deserialize)]
pub struct MixCoverArtData {
	pub id: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum PlaylistDetailIncluded {
	#[serde(rename = "tracks")]
	Track {
		id: String,
		attributes: PlaylistDetailTrackAttrs,
	},
	#[serde(rename = "artworks")]
	Artwork { attributes: ArtworkAttrs },
	#[serde(other)]
	Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistDetailTrackAttrs {
	pub duration: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Creator {
	pub id: i64,
	pub name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Video {
	pub id: i64,
	pub title: String,
	pub duration: i64,
	pub explicit: bool,
	pub artist: Artist,
	pub artists: Vec<Artist>,
	pub album: Option<Album>,
	pub url: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct SearchResult {
	pub artists: Option<SearchResultItems<Artist>>,
	pub albums: Option<SearchResultItems<Album>>,
	pub tracks: Option<SearchResultItems<Track>>,
	pub playlists: Option<SearchResultItems<Playlist>>,
	pub videos: Option<SearchResultItems<Video>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct SearchResultItems<T> {
	pub items: Vec<T>,
	pub limit: Option<i32>,
	pub offset: Option<i32>,
	#[serde(rename = "totalNumberOfItems")]
	pub total_number_of_items: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct PlaybackInfo {
	#[serde(rename = "trackId")]
	pub track_id: Option<i64>,
	#[serde(rename = "assetPresentation")]
	pub asset_presentation: Option<String>,
	#[serde(rename = "audioMode")]
	pub audio_mode: Option<String>,
	#[serde(rename = "audioQuality")]
	pub audio_quality: Option<String>,
	#[serde(rename = "manifestMimeType")]
	pub manifest_mime_type: Option<String>,
	pub manifest: Option<String>,
	#[serde(rename = "trackReplayGain")]
	pub track_replay_gain: Option<f64>,
	#[serde(rename = "trackPeakAmplitude")]
	pub track_peak_amplitude: Option<f64>,
	#[serde(rename = "albumReplayGain")]
	pub album_replay_gain: Option<f64>,
	#[serde(rename = "albumPeakAmplitude")]
	pub album_peak_amplitude: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Lyrics {
	#[serde(rename = "trackId")]
	pub track_id: i64,
	#[serde(rename = "lyricsProvider")]
	pub lyrics_provider: String,
	#[serde(rename = "providerCommontrackId")]
	pub provider_commontrack_id: String,
	#[serde(rename = "providerLyricsId")]
	pub provider_lyrics_id: String,
	pub lyrics: String,
	pub subtitles: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct TrackContributor {
	pub name: String,
	pub role: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct RecommendationItem {
	pub track: Track,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Category {
	pub id: String,
	pub name: String,
	pub path: String,
	pub image: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct UserProfile {
	#[serde(rename = "userId")]
	pub user_id: i64,
	pub username: Option<String>,
	#[serde(rename = "firstName")]
	pub first_name: Option<String>,
	#[serde(rename = "lastName")]
	pub last_name: Option<String>,
	pub email: Option<String>,
	#[serde(rename = "countryCode")]
	pub country_code: Option<String>,
	pub created: Option<String>,
	pub picture: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct FavoriteItem<T> {
	pub created: String,
	pub item: T,
}

macro_rules! impl_cacheable {
	($type:ty, $cache_static:ident) => {
		impl $type {
			pub fn cache(&self) {
				let item = self.clone();
				tokio::spawn(async move {
					$cache_static.insert(item.id, item).await;
				});
			}
		}
	};
}

impl_cacheable!(Album, ALBUM_CACHE);
impl_cacheable!(Track, TRACK_CACHE);
impl_cacheable!(Artist, ARTIST_CACHE);

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_artist_deserialization() {
		let json_data = serde_json::json!({
			"id": 12345,
			"name": "Daft Punk",
			"url": "https://tidal.com/artist/12345",
			"picture": "abc-def",
			"popularity": 95,
			"artistTypes": ["ARTIST"],
			"selectedAlbumCoverFallback": "xyz-123"
		});

		let artist: Artist =
			serde_json::from_value(json_data).expect("Failed to deserialize Artist");
		assert_eq!(artist.id, 12345);
		assert_eq!(artist.name, "Daft Punk");
		assert_eq!(artist.picture.as_deref(), Some("abc-def"));
		assert_eq!(
			artist.selected_album_cover_fallback.as_deref(),
			Some("xyz-123")
		);
	}

	#[test]
	fn test_album_deserialization() {
		let json_data = serde_json::json!({
			"id": 999,
			"title": "Random Access Memories",
			"duration": 4434,
			"numberOfTracks": 13,
			"releaseDate": "2013-05-17",
			"explicit": false,
			"cover": "cover-uuid",
			"audioQuality": "HI_RES_LOSSLESS",
			"copyright": "(C) 2013 Columbia Records",
			"upc": "886443927087",
			"type": "ALBUM",
			"mediaMetadata": {
				"tags": ["DOLBY_ATMOS"]
			}
		});

		let album: Album = serde_json::from_value(json_data).expect("Failed to deserialize Album");
		assert_eq!(album.id, 999);
		assert_eq!(album.title, "Random Access Memories");
		assert_eq!(album.number_of_tracks, Some(13));
		assert_eq!(album.audio_quality.as_deref(), Some("HI_RES_LOSSLESS"));
		assert_eq!(
			album.copyright.as_deref(),
			Some("(C) 2013 Columbia Records")
		);
		assert_eq!(album.upc.as_deref(), Some("886443927087"));
		assert_eq!(album.album_type.as_deref(), Some("ALBUM"));
		assert_eq!(
			album
				.media_metadata
				.as_ref()
				.and_then(|m| m.tags.as_ref())
				.unwrap(),
			&vec!["DOLBY_ATMOS".to_string()]
		);
	}

	#[test]
	fn test_track_deserialization() {
		let json_data = serde_json::json!({
			"id": 555,
			"title": "Get Lucky",
			"duration": 248,
			"trackNumber": 8,
			"volumeNumber": 1,
			"explicit": false,
			"audioQuality": "LOSSLESS",
			"isrc": "USQX91300108",
			"copyright": "(P) 2013 Daft Life",
			"bpm": 116,
			"version": "Radio Edit",
			"artist": {
				"id": 12345,
				"name": "Daft Punk"
			},
			"artists": [{
				"id": 12345,
				"name": "Daft Punk"
			}],
			"album": {
				"id": 999,
				"title": "Random Access Memories"
			},
			"url": "https://tidal.com/track/555"
		});

		let track: Track = serde_json::from_value(json_data).expect("Failed to deserialize Track");
		assert_eq!(track.id, 555);
		assert_eq!(track.title, "Get Lucky");
		assert_eq!(track.track_number, 8);
		assert_eq!(track.artist.name, "Daft Punk");
		assert_eq!(track.album.title, "Random Access Memories");
		assert_eq!(track.isrc.as_deref(), Some("USQX91300108"));
		assert_eq!(track.copyright.as_deref(), Some("(P) 2013 Daft Life"));
		assert_eq!(track.bpm, Some(116.0));
		assert_eq!(track.version.as_deref(), Some("Radio Edit"));
	}

	#[test]
	fn test_track_and_album_optional_metadata_defaults() {
		let track: Track = serde_json::from_value(serde_json::json!({
			"id": 1,
			"title": "Minimal"
		}))
		.expect("Failed to deserialize minimal Track");
		assert_eq!(track.isrc, None);
		assert_eq!(track.copyright, None);
		assert_eq!(track.bpm, None);
		assert_eq!(track.version, None);
		assert_eq!(track.album.copyright, None);
		assert_eq!(track.album.upc, None);
		assert_eq!(track.album.album_type, None);
	}

	#[test]
	fn test_track_contributors_deserialization() {
		let json_data = serde_json::json!({
			"items": [
				{ "name": "Thomas Bangalter", "role": "Composer" },
				{ "name": "Daft Life", "role": "Producer" }
			]
		});
		let res: SearchResultItems<TrackContributor> =
			serde_json::from_value(json_data).expect("Failed to deserialize TrackContributor");
		assert_eq!(
			res.items,
			vec![
				TrackContributor {
					name: "Thomas Bangalter".to_string(),
					role: "Composer".to_string(),
				},
				TrackContributor {
					name: "Daft Life".to_string(),
					role: "Producer".to_string(),
				},
			]
		);
	}
}
