use serde::{Deserialize, Deserializer, Serialize};
use std::borrow::Cow;

fn deserialize_cow_i32_slice<'de, D>(deserializer: D) -> Result<Cow<'static, [i32]>, D::Error>
where
	D: Deserializer<'de>,
{
	Vec::<i32>::deserialize(deserializer).map(Cow::Owned)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Starred {
	#[serde(rename = "artist", skip_serializing_if = "Vec::is_empty", default)]
	pub artist: Vec<Artist>,
	#[serde(rename = "album", skip_serializing_if = "Vec::is_empty", default)]
	pub album: Vec<Album>,
	#[serde(rename = "song", skip_serializing_if = "Vec::is_empty", default)]
	pub song: Vec<Song>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SubsonicLyrics {
	#[serde(rename = "@artist", skip_serializing_if = "Option::is_none")]
	pub artist: Option<String>,
	#[serde(rename = "@title", skip_serializing_if = "Option::is_none")]
	pub title: Option<String>,
	#[serde(rename = "$text")]
	pub value: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LyricsList {
	#[serde(rename = "structuredLyrics", default)]
	pub structured_lyrics: Vec<StructuredLyrics>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct StructuredLyrics {
	#[serde(rename = "@displayArtist", skip_serializing_if = "Option::is_none")]
	pub display_artist: Option<String>,
	#[serde(rename = "@displayTitle", skip_serializing_if = "Option::is_none")]
	pub display_title: Option<String>,
	#[serde(rename = "@lang")]
	pub lang: String,
	#[serde(rename = "@synced")]
	pub synced: bool,
	#[serde(rename = "line", default)]
	pub line: Vec<LyricsLine>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LyricsLine {
	#[serde(rename = "@start", skip_serializing_if = "Option::is_none")]
	pub start: Option<u64>,
	#[serde(rename = "$text")]
	pub value: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct License {
	#[serde(rename = "@valid")]
	pub valid: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OpenSubsonicExtension {
	#[serde(rename = "@name")]
	pub name: Cow<'static, str>,
	#[serde(rename = "versions", deserialize_with = "deserialize_cow_i32_slice")]
	pub versions: Cow<'static, [i32]>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum Child {
	Artist(ArtistNode),
	Album(AlbumNode),
	Song(Box<SongNode>),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ArtistNode {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@parent", skip_serializing_if = "Option::is_none")]
	pub parent: Option<Cow<'static, str>>,
	#[serde(rename = "@title")]
	pub title: String,
	#[serde(rename = "@artist", skip_serializing_if = "Option::is_none")]
	pub artist: Option<String>,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@coverArt", skip_serializing_if = "Option::is_none")]
	pub cover_art: Option<String>,
	#[serde(rename = "@artistId", skip_serializing_if = "Option::is_none")]
	pub artist_id: Option<String>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AlbumNode {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@parent", skip_serializing_if = "Option::is_none")]
	pub parent: Option<Cow<'static, str>>,
	#[serde(rename = "@title")]
	pub title: String,
	#[serde(rename = "@artist", skip_serializing_if = "Option::is_none")]
	pub artist: Option<String>,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@coverArt", skip_serializing_if = "Option::is_none")]
	pub cover_art: Option<String>,
	#[serde(rename = "@duration", skip_serializing_if = "Option::is_none")]
	pub duration: Option<i64>,
	#[serde(rename = "@artistId", skip_serializing_if = "Option::is_none")]
	pub artist_id: Option<String>,
	#[serde(rename = "@year", skip_serializing_if = "Option::is_none")]
	pub year: Option<i32>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@created", skip_serializing_if = "Option::is_none")]
	pub created: Option<String>,
	#[serde(rename = "@explicitStatus", skip_serializing_if = "Option::is_none")]
	pub explicit_status: Option<Cow<'static, str>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SongNode {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@parent", skip_serializing_if = "Option::is_none")]
	pub parent: Option<Cow<'static, str>>,
	#[serde(rename = "@title")]
	pub title: String,
	#[serde(rename = "@album", skip_serializing_if = "Option::is_none")]
	pub album: Option<String>,
	#[serde(rename = "@artist", skip_serializing_if = "Option::is_none")]
	pub artist: Option<String>,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@isVideo", skip_serializing_if = "Option::is_none")]
	pub is_video: Option<bool>,
	#[serde(rename = "@type", skip_serializing_if = "Option::is_none")]
	pub type_: Option<Cow<'static, str>>,
	#[serde(rename = "@coverArt", skip_serializing_if = "Option::is_none")]
	pub cover_art: Option<String>,
	#[serde(rename = "@duration", skip_serializing_if = "Option::is_none")]
	pub duration: Option<i64>,
	#[serde(rename = "@bitRate", skip_serializing_if = "Option::is_none")]
	pub bit_rate: Option<i32>,
	#[serde(rename = "@track", skip_serializing_if = "Option::is_none")]
	pub track: Option<i32>,
	#[serde(rename = "@albumId", skip_serializing_if = "Option::is_none")]
	pub album_id: Option<String>,
	#[serde(rename = "@artistId", skip_serializing_if = "Option::is_none")]
	pub artist_id: Option<String>,
	#[serde(rename = "@size", skip_serializing_if = "Option::is_none")]
	pub size: Option<i64>,
	#[serde(rename = "@suffix", skip_serializing_if = "Option::is_none")]
	pub suffix: Option<Cow<'static, str>>,
	#[serde(rename = "@contentType", skip_serializing_if = "Option::is_none")]
	pub content_type: Option<Cow<'static, str>>,
	#[serde(rename = "@year", skip_serializing_if = "Option::is_none")]
	pub year: Option<i32>,
	#[serde(rename = "@genre", skip_serializing_if = "Option::is_none")]
	pub genre: Option<String>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@path", skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	#[serde(rename = "@playCount", skip_serializing_if = "Option::is_none")]
	pub play_count: Option<i32>,
	#[serde(rename = "@discNumber", skip_serializing_if = "Option::is_none")]
	pub disc_number: Option<i32>,
	#[serde(rename = "@created", skip_serializing_if = "Option::is_none")]
	pub created: Option<String>,
	#[serde(rename = "@explicitStatus", skip_serializing_if = "Option::is_none")]
	pub explicit_status: Option<Cow<'static, str>>,
	#[serde(rename = "replayGain", skip_serializing_if = "Option::is_none")]
	pub replay_gain: Option<ReplayGain>,
}

impl Child {
	pub fn from_artist(artist: Artist, parent_id: impl Into<Cow<'static, str>>) -> Self {
		let artist_id = artist.id;
		let artist_name = artist.name;
		Child::Artist(ArtistNode {
			id: artist_id.clone(),
			parent: Some(parent_id.into()),
			title: artist_name.clone(),
			artist: Some(artist_name),
			is_dir: true,
			cover_art: Some(artist.cover_art),
			artist_id: Some(artist_id),
			starred: artist.starred,
		})
	}

	pub fn from_song(song: Song, parent_id: impl Into<Cow<'static, str>>) -> Self {
		Child::Song(Box::new(SongNode {
			id: song.id,
			parent: Some(parent_id.into()),
			title: song.title,
			album: Some(song.album),
			artist: Some(song.artist),
			is_dir: false,
			is_video: Some(song.is_video),
			type_: Some(song.type_),
			cover_art: Some(song.cover_art),
			duration: Some(song.duration),
			bit_rate: Some(song.bit_rate),
			track: Some(song.track),
			album_id: Some(song.album_id),
			artist_id: Some(song.artist_id),
			size: Some(song.size),
			suffix: Some(song.suffix),
			content_type: Some(song.content_type),
			year: song.year,
			genre: song.genre,
			starred: song.starred,
			path: song.path,
			play_count: song.play_count,
			disc_number: song.disc_number,
			created: song.created,
			explicit_status: song.explicit_status,
			replay_gain: song.replay_gain,
		}))
	}

	pub fn from_album(album: Album, parent_id: impl Into<Cow<'static, str>>) -> Self {
		Child::Album(AlbumNode {
			id: album.id,
			parent: Some(parent_id.into()),
			title: album.name,
			artist: Some(album.artist),
			is_dir: true,
			cover_art: Some(album.cover_art),
			duration: Some(album.duration),
			artist_id: Some(album.artist_id),
			year: album.year,
			starred: album.starred,
			created: Some(album.created),
			explicit_status: album.explicit_status,
		})
	}
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
	#[serde(rename = "@id")]
	pub id: Cow<'static, str>,
	#[serde(rename = "@parent", skip_serializing_if = "Option::is_none")]
	pub parent: Option<Cow<'static, str>>,
	#[serde(rename = "@name")]
	pub name: Cow<'static, str>,
	#[serde(rename = "child", skip_serializing_if = "Option::is_none")]
	pub child: Option<Vec<Child>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename = "subsonic-response")]
pub struct SubsonicResponse {
	#[serde(rename = "@xmlns", skip_serializing_if = "Option::is_none")]
	pub xmlns: Option<Cow<'static, str>>,
	#[serde(rename = "@serverVersion")]
	pub server_version: Cow<'static, str>,
	#[serde(rename = "@status")]
	pub status: Cow<'static, str>,
	#[serde(rename = "@type")]
	pub type_: Cow<'static, str>,
	#[serde(rename = "@version")]
	pub version: Cow<'static, str>,
	#[serde(rename = "@openSubsonic", skip_serializing_if = "Option::is_none")]
	pub open_subsonic: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error: Option<SubsonicError>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub internet_radio_stations: Option<InternetRadioStations>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album_list: Option<AlbumList>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album_list2: Option<AlbumList>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album: Option<Album>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub song: Option<Song>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artist: Option<Artist>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub search_result2: Option<SearchResult2>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub search_result3: Option<SearchResult3>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub top_songs: Option<TopSongs>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub playlists: Option<Playlists>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub playlist: Option<Playlist>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub similar_songs: Option<SimilarSongs>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub music_folders: Option<MusicFolders>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub indexes: Option<Indexes>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub random_songs: Option<RandomSongs>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub songs_by_genre: Option<SongsByGenre>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub starred: Option<Starred>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub starred2: Option<Starred>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub user: Option<User>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub users: Option<Users>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub token_info: Option<TokenInfo>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub genres: Option<Genres>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub play_queue: Option<PlayQueue>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub play_queue_by_index: Option<PlayQueue>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bookmarks: Option<Bookmarks>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub now_playing: Option<NowPlaying>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artists: Option<Indexes>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artist_info: Option<ArtistInfoBase>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artist_info2: Option<ArtistInfoBase>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album_info: Option<AlbumInfo>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album_info2: Option<AlbumInfo>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub license: Option<License>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub open_subsonic_extensions: Option<Cow<'static, [OpenSubsonicExtension]>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lyrics: Option<SubsonicLyrics>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lyrics_list: Option<LyricsList>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub directory: Option<Directory>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumInfo {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub notes: Option<String>,
	#[serde(rename = "musicBrainzId", skip_serializing_if = "Option::is_none")]
	pub music_brainz_id: Option<String>,
	#[serde(rename = "smallImageUrl", skip_serializing_if = "Option::is_none")]
	pub small_image_url: Option<String>,
	#[serde(rename = "mediumImageUrl", skip_serializing_if = "Option::is_none")]
	pub medium_image_url: Option<String>,
	#[serde(rename = "largeImageUrl", skip_serializing_if = "Option::is_none")]
	pub large_image_url: Option<String>,
	#[serde(rename = "lastFmUrl", skip_serializing_if = "Option::is_none")]
	pub last_fm_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistInfoBase {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub biography: Option<String>,
	#[serde(rename = "similarArtist", skip_serializing_if = "Option::is_none")]
	pub similar_artist: Option<Vec<Artist>>,
	#[serde(rename = "smallImageUrl", skip_serializing_if = "Option::is_none")]
	pub small_image_url: Option<String>,
	#[serde(rename = "mediumImageUrl", skip_serializing_if = "Option::is_none")]
	pub medium_image_url: Option<String>,
	#[serde(rename = "largeImageUrl", skip_serializing_if = "Option::is_none")]
	pub large_image_url: Option<String>,
	#[serde(rename = "lastFmUrl", skip_serializing_if = "Option::is_none")]
	pub last_fm_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayQueue {
	#[serde(rename = "@current", skip_serializing_if = "Option::is_none")]
	pub current: Option<String>,
	#[serde(rename = "@currentIndex", skip_serializing_if = "Option::is_none")]
	pub current_index: Option<usize>,
	#[serde(rename = "@position", skip_serializing_if = "Option::is_none")]
	pub position: Option<i64>,
	#[serde(rename = "@username")]
	pub username: String,
	#[serde(rename = "@changed")]
	pub changed: Cow<'static, str>,
	#[serde(rename = "@changedBy")]
	pub changed_by: String,
	#[serde(rename = "@changedSchema", skip_serializing_if = "Option::is_none")]
	pub changed_schema: Option<i64>,
	#[serde(rename = "entry", skip_serializing_if = "Option::is_none")]
	pub entry: Option<Vec<Song>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bookmarks {
	#[serde(default)]
	pub bookmark: Vec<Bookmark>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bookmark {
	#[serde(rename = "@position")]
	pub position: i64,
	#[serde(rename = "@username")]
	pub username: String,
	#[serde(rename = "@comment")]
	pub comment: String,
	#[serde(rename = "@created")]
	pub created: String,
	#[serde(rename = "@changed")]
	pub changed: String,
	pub entry: Song,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NowPlaying {
	#[serde(default)]
	pub entry: Vec<NowPlayingEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NowPlayingEntry {
	#[serde(rename = "@username")]
	pub username: String,
	#[serde(rename = "@minutesAgo")]
	pub minutes_ago: u64,
	#[serde(rename = "@playerId")]
	pub player_id: u32,
	#[serde(
		rename = "@playerName",
		skip_serializing_if = "String::is_empty",
		default
	)]
	pub player_name: String,
	#[serde(rename = "@state")]
	pub state: Cow<'static, str>,
	#[serde(rename = "@positionMs")]
	pub position_ms: u64,
	#[serde(rename = "@playbackRate")]
	pub playback_rate: f64,
	#[serde(flatten)]
	pub song: Song,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Genres {
	#[serde(rename = "genre", skip_serializing_if = "Option::is_none")]
	pub genre: Option<Vec<Genre>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Genre {
	#[serde(rename = "$text")]
	pub value: String,
	#[serde(rename = "@songCount")]
	pub song_count: i32,
	#[serde(rename = "@albumCount")]
	pub album_count: i32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenInfo {
	#[serde(rename = "@username")]
	pub username: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Users {
	pub user: [User; 1],
}

#[derive(Debug, Serialize, Deserialize)]
pub struct User {
	#[serde(rename = "@username")]
	pub username: String,
	#[serde(rename = "@adminRole")]
	pub admin_role: bool,
	#[serde(rename = "@settingsRole")]
	pub settings_role: bool,
	#[serde(rename = "@downloadRole")]
	pub download_role: bool,
	#[serde(rename = "@uploadRole")]
	pub upload_role: bool,
	#[serde(rename = "@playlistRole")]
	pub playlist_role: bool,
	#[serde(rename = "@coverArtRole")]
	pub cover_art_role: bool,
	#[serde(rename = "@commentRole")]
	pub comment_role: bool,
	#[serde(rename = "@podcastRole")]
	pub podcast_role: bool,
	#[serde(rename = "@streamRole")]
	pub stream_role: bool,
	#[serde(rename = "@jukeboxRole")]
	pub jukebox_role: bool,
	#[serde(rename = "@shareRole")]
	pub share_role: bool,
	#[serde(rename = "@scrobblingEnabled")]
	pub scrobbling_enabled: bool,
	#[serde(rename = "@videoConversionRole")]
	pub video_conversion_role: bool,
	pub folder: [i32; 1],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubsonicError {
	#[serde(rename = "@code")]
	pub code: i32,
	#[serde(rename = "@message")]
	pub message: Cow<'static, str>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumList {
	pub album: Vec<Album>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Album {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@name")]
	pub name: String,
	#[serde(rename = "@title", skip_serializing_if = "Option::is_none")]
	pub title: Option<String>,
	#[serde(rename = "@artist")]
	pub artist: String,
	#[serde(rename = "@artistId")]
	pub artist_id: String,
	#[serde(rename = "@coverArt")]
	pub cover_art: String,
	#[serde(rename = "@songCount")]
	pub song_count: i32,
	#[serde(rename = "@duration")]
	pub duration: i64,
	#[serde(rename = "@created")]
	pub created: String,
	#[serde(rename = "@year", skip_serializing_if = "Option::is_none")]
	pub year: Option<i32>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@explicitStatus", skip_serializing_if = "Option::is_none")]
	pub explicit_status: Option<Cow<'static, str>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub song: Option<Vec<Song>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReplayGain {
	#[serde(rename = "@trackGain", skip_serializing_if = "Option::is_none")]
	pub track_gain: Option<f64>,
	#[serde(rename = "@trackPeak", skip_serializing_if = "Option::is_none")]
	pub track_peak: Option<f64>,
	#[serde(rename = "@albumGain", skip_serializing_if = "Option::is_none")]
	pub album_gain: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Song {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@parent")]
	pub parent: String,
	#[serde(rename = "@title")]
	pub title: String,
	#[serde(rename = "@album")]
	pub album: String,
	#[serde(rename = "@artist")]
	pub artist: String,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@isVideo")]
	pub is_video: bool,
	#[serde(rename = "@type")]
	pub type_: Cow<'static, str>,
	#[serde(rename = "@coverArt")]
	pub cover_art: String,
	#[serde(rename = "@duration")]
	pub duration: i64,
	#[serde(rename = "@bitRate")]
	pub bit_rate: i32,
	#[serde(rename = "@track")]
	pub track: i32,
	#[serde(rename = "@albumId")]
	pub album_id: String,
	#[serde(rename = "@artistId")]
	pub artist_id: String,
	#[serde(rename = "@size")]
	pub size: i64,
	#[serde(rename = "@suffix")]
	pub suffix: Cow<'static, str>,
	#[serde(rename = "@contentType")]
	pub content_type: Cow<'static, str>,
	#[serde(rename = "@year", skip_serializing_if = "Option::is_none")]
	pub year: Option<i32>,
	#[serde(rename = "@genre", skip_serializing_if = "Option::is_none")]
	pub genre: Option<String>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@path", skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	#[serde(rename = "@playCount", skip_serializing_if = "Option::is_none")]
	pub play_count: Option<i32>,
	#[serde(rename = "@discNumber", skip_serializing_if = "Option::is_none")]
	pub disc_number: Option<i32>,
	#[serde(rename = "@created", skip_serializing_if = "Option::is_none")]
	pub created: Option<String>,
	#[serde(rename = "@explicitStatus", skip_serializing_if = "Option::is_none")]
	pub explicit_status: Option<Cow<'static, str>>,
	#[serde(rename = "replayGain", skip_serializing_if = "Option::is_none")]
	pub replay_gain: Option<ReplayGain>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Artist {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@name")]
	pub name: String,
	#[serde(rename = "@coverArt")]
	pub cover_art: String,
	#[serde(rename = "@albumCount")]
	pub album_count: i32,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@artistImageUrl", skip_serializing_if = "Option::is_none")]
	pub artist_image_url: Option<String>,
	#[serde(rename = "@userRating", skip_serializing_if = "Option::is_none")]
	pub user_rating: Option<i32>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album: Option<Vec<Album>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubsonicResponseWrapper {
	#[serde(rename = "subsonic-response")]
	pub response: SubsonicResponse,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult2 {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artist: Option<Vec<Artist>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album: Option<Vec<Album>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub song: Option<Vec<Song>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult3 {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artist: Option<Vec<Artist>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album: Option<Vec<Album>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub song: Option<Vec<Song>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopSongs {
	pub song: Vec<Song>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlists {
	pub playlist: Vec<Playlist>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@name")]
	pub name: String,
	#[serde(rename = "@owner", skip_serializing_if = "Option::is_none")]
	pub owner: Option<Cow<'static, str>>,
	#[serde(rename = "@public", skip_serializing_if = "Option::is_none")]
	pub public: Option<bool>,
	#[serde(rename = "@songCount")]
	pub song_count: i32,
	#[serde(rename = "@duration")]
	pub duration: i64,
	#[serde(rename = "@created")]
	pub created: Cow<'static, str>,
	#[serde(rename = "@changed", skip_serializing_if = "Option::is_none")]
	pub changed: Option<String>,
	#[serde(rename = "@coverArt", skip_serializing_if = "Option::is_none")]
	pub cover_art: Option<String>,
	#[serde(rename = "@comment", skip_serializing_if = "Option::is_none")]
	pub comment: Option<String>,
	#[serde(rename = "entry", skip_serializing_if = "Option::is_none")]
	pub entry: Option<Vec<Song>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimilarSongs {
	pub song: Vec<Song>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MusicFolders {
	#[serde(rename = "musicFolder")]
	pub music_folder: Vec<MusicFolder>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MusicFolder {
	#[serde(rename = "@id")]
	pub id: i32,
	#[serde(rename = "@name")]
	pub name: Cow<'static, str>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Indexes {
	#[serde(rename = "@lastModified")]
	pub last_modified: u64,
	#[serde(rename = "@ignoredArticles", skip_serializing_if = "Option::is_none")]
	pub ignored_articles: Option<Cow<'static, str>>,
	pub index: Vec<Index>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Index {
	#[serde(rename = "@name")]
	pub name: Cow<'static, str>,
	pub artist: Vec<Artist>,
}

impl SubsonicResponseWrapper {
	pub fn ok() -> Self {
		Self {
			response: SubsonicResponse {
				server_version: Cow::Borrowed(concat!(env!("CARGO_PKG_VERSION"), " (tidal)")),
				status: Cow::Borrowed("ok"),
				type_: Cow::Borrowed("tidal-subsonic"),
				version: Cow::Borrowed("1.16.1"),
				open_subsonic: Some(true),
				..Default::default()
			},
		}
	}

	pub fn error(code: i32, message: impl Into<Cow<'static, str>>) -> Self {
		let mut resp = Self::ok();
		resp.response.status = Cow::Borrowed("failed");
		resp.response.error = Some(SubsonicError {
			code,
			message: message.into(),
		});
		resp
	}

	pub fn from_upstream_error<E: std::fmt::Debug>(err: &E) -> Self {
		let msg: Cow<'static, str> = if cfg!(debug_assertions) {
			Cow::Owned(format!("Tidal API Error: {:?}", err))
		} else {
			Cow::Borrowed("Upstream dependency failed")
		};
		Self::error(0, msg)
	}

	pub fn with_lyrics(mut self, lyrics: SubsonicLyrics) -> Self {
		self.response.lyrics = Some(lyrics);
		self
	}

	pub fn with_lyrics_list(mut self, lyrics_list: LyricsList) -> Self {
		self.response.lyrics_list = Some(lyrics_list);
		self
	}
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RandomSongs {
	pub song: Vec<Song>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SongsByGenre {
	pub song: Vec<Song>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InternetRadioStations {
	#[serde(
		rename = "internetRadioStation",
		skip_serializing_if = "Option::is_none"
	)]
	pub internet_radio_station: Option<Vec<InternetRadioStation>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InternetRadioStation {
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@name")]
	pub name: String,
	#[serde(rename = "@streamUrl")]
	pub stream_url: String,
	#[serde(rename = "@homePageUrl", skip_serializing_if = "Option::is_none")]
	pub home_page_url: Option<String>,
	#[serde(rename = "@coverArt", skip_serializing_if = "Option::is_none")]
	pub cover_art: Option<String>,
}
