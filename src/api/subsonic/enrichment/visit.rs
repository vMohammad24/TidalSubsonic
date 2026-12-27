use super::{Album, Artist, Item};
use crate::api::subsonic::models::{self, Child, Song};

pub(super) trait Visit {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>));
}

impl<T: Visit> Visit for Option<T> {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
		if let Some(value) = self {
			value.visit(f);
		}
	}
}

impl<T: Visit> Visit for Vec<T> {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
		for item in self {
			item.visit(f);
		}
	}
}

impl Visit for Song {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
		f(Item::Song(self));
	}
}

impl Visit for Album {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
		f(Item::Album(self));
		self.song.visit(f);
	}
}

impl Visit for Artist {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
		f(Item::Artist(self));
		self.album.visit(f);
	}
}

impl Visit for models::Directory {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
		f(Item::Directory(self));
		self.child.visit(f);
	}
}

impl Visit for Child {
	fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
		match self {
			Self::Song(song) => song.visit(f),
			Self::Album(album) => album.visit(f),
			Self::Artist(artist) => f(Item::ArtistNode(artist)),
		}
	}
}

macro_rules! visit_fields {
	($name:ident, $($field:ident),+ $(,)?) => {
		impl Visit for models::$name {
			fn visit(&mut self, f: &mut impl FnMut(Item<'_>)) {
				$(self.$field.visit(f);)+
			}
		}
	};
}

visit_fields!(SearchResult2, song, album, artist);
visit_fields!(SearchResult3, song, album, artist);
visit_fields!(Starred, song, album, artist);
visit_fields!(TopSongs, song);
visit_fields!(SimilarSongs, song);
visit_fields!(SongsByGenre, song);
visit_fields!(RandomSongs, song);
visit_fields!(Playlist, entry);
visit_fields!(Playlists, playlist);
visit_fields!(PlayQueue, entry);
visit_fields!(NowPlaying, entry);
visit_fields!(NowPlayingEntry, song);
visit_fields!(Bookmarks, bookmark);
visit_fields!(Bookmark, entry);
visit_fields!(AlbumList, album);
visit_fields!(ArtistInfoBase, similar_artist);
visit_fields!(Indexes, index);
visit_fields!(Index, artist);
visit_fields!(
	SubsonicResponse,
	song,
	album,
	artist,
	search_result2,
	search_result3,
	album_list,
	album_list2,
	starred,
	starred2,
	top_songs,
	similar_songs,
	similar_songs2,
	random_songs,
	songs_by_genre,
	playlists,
	playlist,
	play_queue,
	play_queue_by_index,
	bookmarks,
	now_playing,
	artist_info,
	artist_info2,
	artists,
	indexes,
	directory,
);
