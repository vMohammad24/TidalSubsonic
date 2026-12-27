use serde::{Deserialize, Deserializer, Serialize};
use std::borrow::Cow;
use std::sync::Arc;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ItemStats {
	#[serde(rename = "@userRating", skip_serializing_if = "Option::is_none")]
	pub user_rating: Option<i16>,
	#[serde(rename = "@averageRating", skip_serializing_if = "Option::is_none")]
	pub average_rating: Option<f64>,
	#[serde(rename = "@playCount", skip_serializing_if = "Option::is_none")]
	pub play_count: Option<i64>,
	#[serde(rename = "@played", skip_serializing_if = "Option::is_none")]
	pub played: Option<chrono::DateTime<chrono::Utc>>,
	#[serde(rename = "@bookmarkPosition", skip_serializing_if = "Option::is_none")]
	pub bookmark_position: Option<i64>,
}

fn is_empty_slice<T>(values: &[T]) -> bool {
	values.is_empty()
}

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
	pub value: LyricsText,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(from = "String")]
pub enum LyricsText {
	Cached(std::sync::Arc<crate::tidal::models::Lyrics>),
	Plain(String),
}

impl LyricsText {
	pub fn as_str(&self) -> &str {
		match self {
			Self::Cached(source) => source.lyrics.trim_start_matches('\u{feff}'),
			Self::Plain(text) => text,
		}
	}
}

impl From<String> for LyricsText {
	fn from(text: String) -> Self {
		Self::Plain(text)
	}
}

impl Serialize for LyricsText {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(self.as_str())
	}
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
	Song(Box<Song>),
	Album(Box<Album>),
	Artist(ArtistNode),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ArtistNode {
	#[serde(flatten)]
	pub stats: ItemStats,
	#[serde(flatten, with = "directory_artist_id")]
	pub id: String,
	#[serde(rename = "@parent")]
	pub parent: Cow<'static, str>,
	#[serde(flatten, with = "directory_artist_name")]
	pub title: String,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@coverArt")]
	pub cover_art: String,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
}

impl Child {
	pub fn from_artist(artist: Artist, parent_id: impl Into<Cow<'static, str>>) -> Self {
		Self::Artist(ArtistNode {
			id: artist.id,
			parent: parent_id.into(),
			title: artist.name,
			is_dir: true,
			cover_art: artist.cover_art,
			starred: artist.starred,
			stats: artist.stats,
		})
	}

	pub fn from_song(mut song: Song, parent_id: impl AsRef<str>) -> Self {
		if song.parent != parent_id.as_ref() {
			parent_id.as_ref().clone_into(&mut song.parent);
		}
		Self::Song(Box::new(song))
	}

	pub fn from_album(mut album: Album, parent_id: impl AsRef<str>) -> Self {
		if album.parent.as_deref() != Some(parent_id.as_ref()) {
			album.parent = Some(parent_id.as_ref().to_owned());
		}
		album.song = None;
		Self::Album(Box::new(album))
	}
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
	#[serde(flatten)]
	pub stats: ItemStats,
	#[serde(rename = "@id")]
	pub id: Cow<'static, str>,
	#[serde(rename = "@parent", skip_serializing_if = "Option::is_none")]
	pub parent: Option<Cow<'static, str>>,
	#[serde(rename = "@name")]
	pub name: Cow<'static, str>,
	#[serde(rename = "@coverArt", skip_serializing_if = "Option::is_none")]
	pub cover_art: Option<String>,
	#[serde(rename = "@albumCount", skip_serializing_if = "Option::is_none")]
	pub album_count: Option<usize>,
	#[serde(rename = "@songCount", skip_serializing_if = "Option::is_none")]
	pub song_count: Option<usize>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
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
	pub similar_songs2: Option<SimilarSongs>,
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

macro_rules! string_aliases {
	($module:ident, $key:literal, $($alias:literal),+) => {
		mod $module {
			use serde::{Deserialize, Deserializer, Serializer, ser::SerializeMap};

			pub fn serialize<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
				let mut fields = serializer.serialize_map(None)?;
				fields.serialize_entry($key, value)?;
				$(fields.serialize_entry($alias, value)?;)+
				fields.end()
			}

			pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
				#[derive(Deserialize)]
				struct Field {
					#[serde(rename = $key)]
					value: String,
				}
				Field::deserialize(deserializer).map(|f| f.value)
			}
		}
	};
}

string_aliases!(directory_artist_id, "@id", "@artistId");
string_aliases!(directory_artist_name, "@title", "@artist");
string_aliases!(artist_name, "@name", "@sortName");
string_aliases!(album_name, "@name", "@title", "@album", "@sortName");
string_aliases!(song_title, "@title", "@sortName");
string_aliases!(song_credit, "@artist", "@displayArtist");
string_aliases!(
	album_credit,
	"@artist",
	"@displayArtist",
	"@displayAlbumArtist"
);

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ArtistRef {
	#[serde(rename = "@id", serialize_with = "artist_ref_id", default)]
	pub id: Option<String>,
	#[serde(rename = "@name")]
	pub name: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Contributor {
	#[serde(rename = "@role")]
	pub role: String,
	#[serde(rename = "@subRole", skip_serializing_if = "Option::is_none")]
	pub sub_role: Option<String>,
	pub artist: ArtistRef,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RecordLabel {
	#[serde(rename = "@name")]
	pub name: Arc<str>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct ItemDate {
	#[serde(rename = "@year")]
	pub year: i32,
	#[serde(rename = "@month", skip_serializing_if = "Option::is_none")]
	pub month: Option<u32>,
	#[serde(rename = "@day", skip_serializing_if = "Option::is_none")]
	pub day: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ItemGenre {
	#[serde(rename = "@name")]
	pub name: Arc<str>,
}

mod genres {
	use super::ItemGenre;
	use serde::{Deserialize, Deserializer, Serializer, ser::SerializeMap};

	pub fn serialize<S: Serializer>(
		values: &[ItemGenre],
		serializer: S,
	) -> Result<S::Ok, S::Error> {
		let mut fields = serializer.serialize_map(None)?;
		if let Some(first) = values.first() {
			fields.serialize_entry("@genre", &first.name)?;
			fields.serialize_entry("genres", values)?;
		}
		fields.end()
	}

	pub fn deserialize<'de, D: Deserializer<'de>>(
		deserializer: D,
	) -> Result<Vec<ItemGenre>, D::Error> {
		#[derive(Deserialize)]
		struct Fields {
			#[serde(default)]
			genres: Vec<ItemGenre>,
		}
		Fields::deserialize(deserializer).map(|f| f.genres)
	}
}

mod album_artists {
	use super::ArtistRef;
	use serde::{Deserialize, Deserializer, Serializer, ser::SerializeMap};

	pub fn serialize<S: Serializer>(
		values: &[ArtistRef],
		serializer: S,
	) -> Result<S::Ok, S::Error> {
		let mut fields = serializer.serialize_map(None)?;
		if !values.is_empty() {
			fields.serialize_entry("artists", values)?;
			fields.serialize_entry("albumArtists", values)?;
		}
		fields.end()
	}

	pub fn deserialize<'de, D: Deserializer<'de>>(
		deserializer: D,
	) -> Result<Vec<ArtistRef>, D::Error> {
		#[derive(Deserialize)]
		struct Fields {
			#[serde(default)]
			artists: Vec<ArtistRef>,
		}
		Fields::deserialize(deserializer).map(|f| f.artists)
	}
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Album {
	#[serde(flatten)]
	pub stats: ItemStats,
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@parent", skip_serializing_if = "Option::is_none")]
	pub parent: Option<String>,
	#[serde(flatten, with = "album_name")]
	pub name: String,
	#[serde(flatten, with = "album_credit")]
	pub artist: String,
	#[serde(rename = "@artistId")]
	pub artist_id: String,
	#[serde(rename = "@coverArt")]
	pub cover_art: String,
	#[serde(rename = "@songCount")]
	pub song_count: i32,
	#[serde(rename = "@duration")]
	pub duration: i64,
	#[serde(rename = "@created", skip_serializing_if = "String::is_empty", default)]
	pub created: String,
	#[serde(rename = "@year", skip_serializing_if = "Option::is_none")]
	pub year: Option<i32>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@explicitStatus", skip_serializing_if = "Option::is_none")]
	pub explicit_status: Option<Cow<'static, str>>,
	#[serde(rename = "@mediaType")]
	pub media_type: Cow<'static, str>,
	#[serde(rename = "@version", skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
	#[serde(rename = "@isCompilation", skip_serializing_if = "Option::is_none")]
	pub is_compilation: Option<bool>,
	#[serde(flatten, with = "album_artists")]
	pub artists: Vec<ArtistRef>,
	#[serde(flatten, with = "genres")]
	pub genres: Vec<ItemGenre>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub release_types: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub release_date: Option<ItemDate>,
	#[serde(default, skip_serializing_if = "is_empty_slice")]
	pub record_labels: Arc<[RecordLabel]>,
	#[serde(default, skip_serializing_if = "is_empty_slice")]
	pub moods: Arc<[Arc<str>]>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub song: Option<Vec<Song>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ReplayGain {
	#[serde(rename = "@trackGain", skip_serializing_if = "Option::is_none")]
	pub track_gain: Option<f64>,
	#[serde(rename = "@trackPeak", skip_serializing_if = "Option::is_none")]
	pub track_peak: Option<f64>,
	#[serde(rename = "@albumGain", skip_serializing_if = "Option::is_none")]
	pub album_gain: Option<f64>,
	#[serde(rename = "@albumPeak", skip_serializing_if = "Option::is_none")]
	pub album_peak: Option<f64>,
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
	*value == T::default()
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Song {
	#[serde(flatten)]
	pub stats: ItemStats,
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(rename = "@parent")]
	pub parent: String,
	#[serde(flatten, with = "song_title")]
	pub title: String,
	#[serde(rename = "@album")]
	pub album: String,
	#[serde(flatten, with = "song_credit")]
	pub artist: String,
	#[serde(rename = "@isDir")]
	pub is_dir: bool,
	#[serde(rename = "@isVideo")]
	pub is_video: bool,
	#[serde(rename = "@type")]
	pub type_: Cow<'static, str>,
	#[serde(rename = "@mediaType")]
	pub media_type: Cow<'static, str>,
	#[serde(rename = "@coverArt")]
	pub cover_art: String,
	#[serde(rename = "@duration")]
	pub duration: i64,
	#[serde(rename = "@bitRate", default, skip_serializing_if = "is_zero")]
	pub bit_rate: i32,
	#[serde(rename = "@track")]
	pub track: i32,
	#[serde(rename = "@albumId")]
	pub album_id: String,
	#[serde(rename = "@artistId")]
	pub artist_id: String,
	#[serde(rename = "@size", default, skip_serializing_if = "is_zero")]
	pub size: i64,
	#[serde(rename = "@suffix", default, skip_serializing_if = "is_zero")]
	pub suffix: Cow<'static, str>,
	#[serde(rename = "@contentType", default, skip_serializing_if = "is_zero")]
	pub content_type: Cow<'static, str>,
	#[serde(rename = "@year", skip_serializing_if = "Option::is_none")]
	pub year: Option<i32>,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@path", skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	#[serde(rename = "@discNumber", skip_serializing_if = "Option::is_none")]
	pub disc_number: Option<i32>,
	#[serde(rename = "@created", skip_serializing_if = "Option::is_none")]
	pub created: Option<String>,
	#[serde(rename = "@explicitStatus", skip_serializing_if = "Option::is_none")]
	pub explicit_status: Option<Cow<'static, str>>,
	#[serde(rename = "@bpm", skip_serializing_if = "Option::is_none")]
	pub bpm: Option<i32>,
	#[serde(rename = "@bitDepth", skip_serializing_if = "Option::is_none")]
	pub bit_depth: Option<u32>,
	#[serde(rename = "@samplingRate", skip_serializing_if = "Option::is_none")]
	pub sampling_rate: Option<u32>,
	#[serde(rename = "@channelCount", skip_serializing_if = "Option::is_none")]
	pub channel_count: Option<u32>,
	#[serde(
		rename = "@displayAlbumArtist",
		skip_serializing_if = "Option::is_none"
	)]
	pub display_album_artist: Option<Arc<str>>,
	#[serde(rename = "@displayComposer", skip_serializing_if = "Option::is_none")]
	pub display_composer: Option<Arc<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub replay_gain: Option<ReplayGain>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub isrc: Option<[String; 1]>,
	#[serde(flatten, with = "genres")]
	pub genres: Vec<ItemGenre>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub artists: Vec<ArtistRef>,
	#[serde(default, skip_serializing_if = "is_empty_slice")]
	pub album_artists: Arc<[ArtistRef]>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub contributors: Option<Arc<Vec<Contributor>>>,
	#[serde(default, skip_serializing_if = "is_empty_slice")]
	pub moods: Arc<[Arc<str>]>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Artist {
	#[serde(flatten)]
	pub stats: ItemStats,
	#[serde(rename = "@id")]
	pub id: String,
	#[serde(flatten, with = "artist_name")]
	pub name: String,
	#[serde(rename = "@coverArt")]
	pub cover_art: String,
	#[serde(rename = "@albumCount")]
	pub album_count: i32,
	#[serde(rename = "@starred", skip_serializing_if = "Option::is_none")]
	pub starred: Option<String>,
	#[serde(rename = "@artistImageUrl", skip_serializing_if = "Option::is_none")]
	pub artist_image_url: Option<String>,
	#[serde(default, skip_serializing_if = "is_empty_slice")]
	pub roles: Arc<[String]>,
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
	#[serde(rename = "@readonly", default)]
	pub readonly: bool,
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

fn artist_ref_id<S: serde::Serializer>(
	id: &Option<String>,
	serializer: S,
) -> Result<S::Ok, S::Error> {
	serializer.serialize_str(id.as_deref().unwrap_or_default())
}
