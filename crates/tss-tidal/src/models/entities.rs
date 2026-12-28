use crate::tidal::api::{ALBUM_CACHE, ARTIST_CACHE, TRACK_CACHE};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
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
	pub version: Option<String>,
	pub is_compilation: Option<bool>,
	pub genre: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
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

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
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
	pub genre: Option<String>,
	pub contributors: Option<Vec<TrackContributor>>,
	pub version: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct MediaMetadata {
	pub tags: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Playlist {
	pub uuid: String,
	pub title: String,
	#[serde(rename = "type")]
	pub playlist_type: Option<String>,
	pub public_playlist: Option<bool>,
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
	pub access_type: Option<String>,
	#[serde(rename = "createdAt", alias = "created")]
	pub created: Option<String>,
	#[serde(rename = "lastModifiedAt", alias = "lastUpdated")]
	pub last_updated: Option<String>,
	pub duration: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub number_of_track_items: Option<i32>,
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

pub type MixGains = std::collections::HashMap<i64, (Option<f64>, Option<f64>)>;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PlaylistDetail {
	pub id: String,
	pub name: String,
	pub description: Option<String>,
	pub created: Option<String>,
	pub last_updated: Option<String>,
	pub public_playlist: Option<bool>,
	pub song_count: i32,
	pub duration_secs: i64,
	pub cover_art: Option<String>,
	pub track_ids: Vec<String>,
	#[serde(skip)]
	pub track_gains: MixGains,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MixPlaylistInfo {
	pub id: String,
	pub name: String,
	pub description: Option<String>,
	pub cover_art: Option<String>,
	pub created: Option<String>,
	pub last_updated: Option<String>,
	pub public_playlist: Option<bool>,
	pub song_count: i32,
	pub duration_secs: i64,
}

#[derive(Debug, Deserialize)]
pub struct MixEndpointResponse {
	pub included: Option<Vec<MixIncluded>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum MixIncluded {
	#[serde(rename = "tracks")]
	Track {
		id: String,
		attributes: PlaylistDetailTrackAttrs,
	},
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
	pub created_at: Option<String>,
	pub last_modified_at: Option<String>,
	pub access_type: Option<String>,
	pub number_of_items: Option<i32>,
	pub number_of_track_items: Option<i32>,
	pub duration: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MixPlaylistRelationships {
	pub items: Option<Box<PlaylistItems>>,
	#[serde(rename = "coverArt")]
	pub cover_art: Option<MixCoverArtRelationship>,
}

#[derive(Debug, Deserialize)]
pub struct PlaylistItems {
	pub data: Option<Vec<PlaylistItem>>,
	pub links: Option<PlaylistLinks>,
	pub included: Option<Vec<PlaylistDetailIncluded>>,
}

#[derive(Debug, Deserialize)]
pub struct PlaylistItem {
	pub id: String,
	#[serde(rename = "type")]
	pub kind: PlaylistItemKind,
}

#[derive(Debug, Deserialize)]
pub enum PlaylistItemKind {
	#[serde(rename = "tracks")]
	Track,
	#[serde(other)]
	Other,
}

#[derive(Debug, Deserialize)]
pub struct PlaylistLinks {
	pub meta: Option<PlaylistPageMeta>,
	pub next: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PlaylistPageMeta {
	#[serde(rename = "nextCursor")]
	pub next_cursor: Option<String>,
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

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedSearchResult {
	pub artists: Option<SearchResultItems<Arc<Artist>>>,
	pub albums: Option<SearchResultItems<Arc<Album>>>,
	pub tracks: Option<SearchResultItems<Arc<Track>>>,
	pub playlists: Option<SearchResultItems<Playlist>>,
	pub videos: Option<SearchResultItems<Video>>,
	#[serde(skip)]
	owned: tokio::sync::Mutex<std::sync::Weak<SearchResult>>,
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
	pub bit_depth: Option<u32>,
	#[serde(alias = "samplingRate")]
	pub sample_rate: Option<u32>,
	#[serde(alias = "channels")]
	pub channel_count: Option<u32>,
	#[serde(alias = "bitrate")]
	pub bit_rate: Option<u32>,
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
	pub has_tracks: Option<bool>,
	pub has_albums: Option<bool>,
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
	#[serde(rename = "countryCode", alias = "country")]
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

fn shrink_vec<T>(vec: &mut Vec<T>) {
	if vec.capacity() > vec.len() {
		vec.shrink_to_fit();
	}
}

fn opt_string_bytes(value: &Option<String>) -> usize {
	value.as_ref().map_or(0, String::capacity)
}

fn str_vec_bytes(values: &[String], capacity: usize) -> usize {
	capacity * std::mem::size_of::<String>() + values.iter().map(String::capacity).sum::<usize>()
}

fn opt_str_vec_bytes(values: &Option<Vec<String>>) -> usize {
	values
		.as_ref()
		.map_or(0, |v| str_vec_bytes(v, v.capacity()))
}

impl MediaMetadata {
	pub(crate) fn shrink_for_cache(&mut self) {
		if let Some(tags) = &mut self.tags {
			shrink_vec(tags);
		}
	}

	pub(crate) fn heap_bytes(&self) -> usize {
		opt_str_vec_bytes(&self.tags)
	}
}

impl Artist {
	pub(crate) fn shrink_for_cache(&mut self) {
		if let Some(types) = &mut self.artist_types {
			shrink_vec(types);
		}
	}

	pub(crate) fn heap_bytes(&self) -> usize {
		self.name.capacity()
			+ opt_string_bytes(&self.url)
			+ opt_string_bytes(&self.picture)
			+ opt_str_vec_bytes(&self.artist_types)
			+ opt_string_bytes(&self.selected_album_cover_fallback)
	}

	pub(crate) fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>() + self.heap_bytes()
	}
}

impl Album {
	pub(crate) fn shrink_for_cache(&mut self) {
		if let Some(artist) = &mut self.artist {
			artist.shrink_for_cache();
		}
		if let Some(artists) = &mut self.artists {
			for artist in artists.iter_mut() {
				artist.shrink_for_cache();
			}
			shrink_vec(artists);
		}
		if let Some(modes) = &mut self.audio_modes {
			shrink_vec(modes);
		}
		if let Some(meta) = &mut self.media_metadata {
			meta.shrink_for_cache();
		}
	}

	pub(crate) fn heap_bytes(&self) -> usize {
		let artists_bytes = self.artists.as_ref().map_or(0, |list| {
			list.capacity() * std::mem::size_of::<Artist>()
				+ list.iter().map(Artist::heap_bytes).sum::<usize>()
		});
		self.title.capacity()
			+ opt_string_bytes(&self.stream_start_date)
			+ opt_string_bytes(&self.release_date)
			+ opt_string_bytes(&self.cover)
			+ opt_string_bytes(&self.video_cover)
			+ self.artist.as_ref().map_or(0, Artist::heap_bytes)
			+ artists_bytes
			+ opt_string_bytes(&self.audio_quality)
			+ opt_str_vec_bytes(&self.audio_modes)
			+ self
				.media_metadata
				.as_ref()
				.map_or(0, MediaMetadata::heap_bytes)
			+ opt_string_bytes(&self.copyright)
			+ opt_string_bytes(&self.upc)
			+ opt_string_bytes(&self.album_type)
			+ opt_string_bytes(&self.version)
			+ opt_string_bytes(&self.genre)
	}

	pub fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>() + self.heap_bytes()
	}
}

impl Track {
	pub(crate) fn shrink_for_cache(&mut self) {
		self.artist.shrink_for_cache();
		for artist in &mut self.artists {
			artist.shrink_for_cache();
		}
		shrink_vec(&mut self.artists);
		self.album.shrink_for_cache();
		if let Some(contributors) = &mut self.contributors {
			shrink_vec(contributors);
		}
		if let Some(modes) = &mut self.audio_modes {
			shrink_vec(modes);
		}
		if let Some(meta) = &mut self.media_metadata {
			meta.shrink_for_cache();
		}
	}

	pub(crate) fn heap_bytes(&self) -> usize {
		let artists_bytes = self.artists.capacity() * std::mem::size_of::<Artist>()
			+ self.artists.iter().map(Artist::heap_bytes).sum::<usize>();
		self.title.capacity()
			+ opt_string_bytes(&self.audio_quality)
			+ self.artist.heap_bytes()
			+ artists_bytes
			+ self.album.heap_bytes()
			+ self.url.capacity()
			+ opt_str_vec_bytes(&self.audio_modes)
			+ opt_string_bytes(&self.release_date)
			+ opt_string_bytes(&self.stream_start_date)
			+ self
				.media_metadata
				.as_ref()
				.map_or(0, MediaMetadata::heap_bytes)
			+ opt_string_bytes(&self.isrc)
			+ opt_string_bytes(&self.copyright)
			+ opt_string_bytes(&self.version)
			+ opt_string_bytes(&self.genre)
			+ self.contributors.as_ref().map_or(0, |contributors| {
				contributors.capacity() * std::mem::size_of::<TrackContributor>()
					+ contributors
						.iter()
						.map(|c| c.name.capacity() + c.role.capacity())
						.sum::<usize>()
			})
	}

	pub(crate) fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>() + self.heap_bytes()
	}
}

impl Playlist {
	pub(crate) fn heap_bytes(&self) -> usize {
		self.uuid.capacity()
			+ self.title.capacity()
			+ opt_string_bytes(&self.playlist_type)
			+ opt_string_bytes(&self.description)
			+ self
				.creator
				.as_ref()
				.map_or(0, |c| opt_string_bytes(&c.name))
			+ opt_string_bytes(&self.image)
			+ opt_string_bytes(&self.url)
			+ opt_string_bytes(&self.created)
			+ opt_string_bytes(&self.last_updated)
			+ opt_string_bytes(&self.square_image)
			+ opt_string_bytes(&self.custom_image_url)
	}
}

impl Video {
	pub(crate) fn shrink_for_cache(&mut self) {
		self.artist.shrink_for_cache();
		for artist in &mut self.artists {
			artist.shrink_for_cache();
		}
		shrink_vec(&mut self.artists);
		if let Some(album) = &mut self.album {
			album.shrink_for_cache();
		}
	}

	pub(crate) fn heap_bytes(&self) -> usize {
		self.title.capacity()
			+ self.artist.heap_bytes()
			+ self.artists.capacity() * std::mem::size_of::<Artist>()
			+ self.artists.iter().map(Artist::heap_bytes).sum::<usize>()
			+ self.album.as_ref().map_or(0, Album::heap_bytes)
			+ self.url.capacity()
	}
}

impl<T> SearchResultItems<T> {
	fn share(self, cache: impl FnMut(T) -> Arc<T>) -> SearchResultItems<Arc<T>> {
		SearchResultItems {
			items: self.items.into_iter().map(cache).collect(),
			limit: self.limit,
			offset: self.offset,
			total_number_of_items: self.total_number_of_items,
		}
	}

	fn retained_bytes(&self, heap_bytes: impl Fn(&T) -> usize) -> usize {
		self.items.capacity() * size_of::<T>() + self.items.iter().map(heap_bytes).sum::<usize>()
	}
}

impl<T: Clone> SearchResultItems<Arc<T>> {
	fn owned(&self) -> SearchResultItems<T> {
		SearchResultItems {
			items: self
				.items
				.iter()
				.map(|item| item.as_ref().clone())
				.collect(),
			limit: self.limit,
			offset: self.offset,
			total_number_of_items: self.total_number_of_items,
		}
	}
}

impl SearchResult {
	pub fn into_cached_arc(mut self) -> Arc<SharedSearchResult> {
		if let Some(playlists) = &mut self.playlists {
			shrink_vec(&mut playlists.items);
		}
		if let Some(videos) = &mut self.videos {
			for video in &mut videos.items {
				video.shrink_for_cache();
			}
			shrink_vec(&mut videos.items);
		}
		Arc::new(SharedSearchResult {
			artists: self.artists.map(|page| page.share(Artist::into_cached_arc)),
			albums: self.albums.map(|page| page.share(Album::into_cached_arc)),
			tracks: self.tracks.map(|page| page.share(Track::into_cached_arc)),
			playlists: self.playlists,
			videos: self.videos,
			owned: Default::default(),
		})
	}
}

impl SharedSearchResult {
	pub(crate) fn owned(&self) -> SearchResult {
		SearchResult {
			artists: self.artists.as_ref().map(SearchResultItems::owned),
			albums: self.albums.as_ref().map(SearchResultItems::owned),
			tracks: self.tracks.as_ref().map(SearchResultItems::owned),
			playlists: self.playlists.clone(),
			videos: self.videos.clone(),
		}
	}

	pub(crate) async fn owned_arc(&self) -> Arc<SearchResult> {
		let mut weak = self.owned.lock().await;
		if let Some(result) = weak.upgrade() {
			return result;
		}
		let result = Arc::new(self.owned());
		*weak = Arc::downgrade(&result);
		result
	}

	pub(crate) fn estimated_bytes(&self) -> usize {
		const ARC_HEADER: usize = 2 * size_of::<usize>();
		let mut total = size_of::<Self>() + ARC_HEADER;
		if let Some(page) = &self.artists {
			total += page.retained_bytes(|item| ARC_HEADER + item.estimated_bytes());
		}
		if let Some(page) = &self.albums {
			total += page.retained_bytes(|item| ARC_HEADER + item.estimated_bytes());
		}
		if let Some(page) = &self.tracks {
			total += page.retained_bytes(|item| ARC_HEADER + item.estimated_bytes());
		}
		if let Some(page) = &self.playlists {
			total += page.retained_bytes(Playlist::heap_bytes);
		}
		if let Some(page) = &self.videos {
			total += page.retained_bytes(Video::heap_bytes);
		}
		total
	}
}

impl ArtistBio {
	pub(crate) fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>()
			+ opt_string_bytes(&self.source)
			+ opt_string_bytes(&self.last_updated)
			+ self.text.capacity()
			+ opt_string_bytes(&self.summary)
	}
}

impl Lyrics {
	pub(crate) fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>()
			+ self.lyrics_provider.capacity()
			+ self.provider_commontrack_id.capacity()
			+ self.provider_lyrics_id.capacity()
			+ self.lyrics.capacity()
			+ self.subtitles.capacity()
	}
}

impl TrackContributor {
	pub(crate) fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>() + self.name.capacity() + self.role.capacity()
	}
}

impl MixPlaylistInfo {
	pub(crate) fn estimated_bytes(&self) -> usize {
		std::mem::size_of::<Self>()
			+ self.id.capacity()
			+ self.name.capacity()
			+ opt_string_bytes(&self.description)
			+ opt_string_bytes(&self.created)
			+ opt_string_bytes(&self.last_updated)
			+ opt_string_bytes(&self.cover_art)
	}
}

pub(crate) fn share_cached_arc<T: PartialEq + Send + Sync + 'static>(
	cache: &moka::sync::Cache<i64, Arc<T>>,
	id: i64,
	item: Arc<T>,
) -> Arc<T> {
	let cached = cache.get_with_by_ref(&id, || Arc::clone(&item));
	if Arc::ptr_eq(&cached, &item) || *cached == *item {
		cached
	} else {
		item
	}
}

macro_rules! impl_cacheable {
	($type:ty, $cache_static:ident) => {
		impl $type {
			pub fn cache(&self) {
				if $cache_static.contains_key(&self.id) {
					return;
				}
				let mut item = self.clone();
				item.shrink_for_cache();
				$cache_static.insert(item.id, std::sync::Arc::new(item));
			}

			pub fn cache_owned(mut self) {
				if $cache_static.contains_key(&self.id) {
					return;
				}
				self.shrink_for_cache();
				$cache_static.insert(self.id, std::sync::Arc::new(self));
			}

			pub fn cache_arc(item: std::sync::Arc<Self>) {
				if $cache_static.contains_key(&item.id) {
					return;
				}
				$cache_static.insert(item.id, item);
			}

			pub fn into_cached_arc(mut self) -> Arc<Self> {
				self.shrink_for_cache();
				share_cached_arc(&$cache_static, self.id, Arc::new(self))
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

	#[test]
	fn test_shrink_for_cache_reclaims_vec_slack_and_estimates_bytes() {
		let mut artists = Vec::with_capacity(16);
		artists.push(Artist {
			id: 1,
			name: "Daft Punk".to_string(),
			..Default::default()
		});
		let mut track = Track {
			id: 99,
			title: "Aerodynamic".to_string(),
			artists,
			..Default::default()
		};

		let before_bytes = track.estimated_bytes();
		assert!(track.artists.capacity() >= 16);

		track.shrink_for_cache();
		assert_eq!(track.artists.capacity(), 1);
		assert!(track.estimated_bytes() < before_bytes);
	}

	#[test]
	fn test_cache_skips_existing_entries_and_accepts_arc() {
		let id = 999_888_777;
		let original = std::sync::Arc::new(Album {
			id,
			title: "Original".to_string(),
			..Default::default()
		});
		Album::cache_arc(std::sync::Arc::clone(&original));

		let duplicate = Album {
			id,
			title: "Should Not Replace".to_string(),
			..Default::default()
		};
		duplicate.cache();
		Album::cache_arc(std::sync::Arc::new(duplicate.clone()));
		duplicate.cache_owned();

		let cached = ALBUM_CACHE.get(&id).expect("album cached");
		assert!(std::sync::Arc::ptr_eq(&original, &cached));
		assert_eq!(cached.title, "Original");
		ALBUM_CACHE.invalidate(&id);

		let id2 = 999_888_778;
		let inserted = Album {
			id: id2,
			title: "Inserted".to_string(),
			..Default::default()
		}
		.into_cached_arc();
		let cached2 = ALBUM_CACHE.get(&id2).expect("second album cached");
		assert!(std::sync::Arc::ptr_eq(&inserted, &cached2));
		ALBUM_CACHE.invalidate(&id2);
	}
}
