pub mod mapping;
pub mod middleware;
pub mod models;
pub mod response;

mod bookmarks;
pub mod browsing;
mod enrichment;
pub mod interaction;
pub mod media;
mod now_playing;
#[cfg(test)]
mod playback_tests;
pub mod playlists;
#[cfg(test)]
mod rating_tests;
pub(crate) mod reads;
mod report_playback;
pub mod search;
pub mod starred;
pub mod system;
pub mod user;
pub mod visibility;

use actix_web::web;

macro_rules! sub_route {
	($cfg:expr, $path:expr, $handler:path) => {
		$cfg = $cfg
			.service(
				actix_web::web::resource($path)
					.route(actix_web::web::get().to($handler))
					.route(actix_web::web::post().to($handler)),
			)
			.service(
				actix_web::web::resource(concat!($path, ".view"))
					.route(actix_web::web::get().to($handler))
					.route(actix_web::web::post().to($handler)),
			)
	};
}

pub fn config(cfg: &mut web::ServiceConfig) {
	let mut scope = web::scope("/rest").wrap(crate::api::subsonic::middleware::SubsonicAuth);

	sub_route!(scope, "/ping", system::ping);
	sub_route!(scope, "/getCoverArt", media::get_cover_art);
	sub_route!(scope, "/getLicense", system::get_license);
	sub_route!(scope, "/tokenInfo", system::token_info);
	sub_route!(
		scope,
		"/getOpenSubsonicExtensions",
		system::get_open_subsonic_extensions
	);
	sub_route!(scope, "/search3", search::search3);
	sub_route!(scope, "/search", search::search2);
	sub_route!(scope, "/search2", search::search2);

	// Browsing
	sub_route!(scope, "/getMusicFolders", browsing::get_music_folders);
	sub_route!(scope, "/getMusicDirectory", browsing::get_music_directory);
	sub_route!(scope, "/getIndexes", browsing::get_indexes);
	sub_route!(scope, "/getTopSongs", browsing::get_top_songs);
	sub_route!(scope, "/getSimilarSongs", browsing::get_similar_songs);
	sub_route!(scope, "/getSimilarSongs2", browsing::get_similar_songs);
	sub_route!(scope, "/getArtists", browsing::get_artists);
	sub_route!(scope, "/getArtistInfo", browsing::get_artist_info);
	sub_route!(scope, "/getArtistInfo2", browsing::get_artist_info);
	sub_route!(scope, "/getRandomSongs", browsing::get_random_songs);
	sub_route!(scope, "/getSongsByGenre", browsing::get_songs_by_genre);
	sub_route!(scope, "/getGenres", browsing::get_genres);
	sub_route!(
		scope,
		"/getInternetRadioStations",
		browsing::get_internet_radio_stations
	);
	sub_route!(scope, "/getAlbumList", browsing::get_album_list);
	sub_route!(scope, "/getAlbumList2", browsing::get_album_list);
	sub_route!(scope, "/getAlbum", browsing::get_album);
	sub_route!(scope, "/getArtist", browsing::get_artist);
	sub_route!(scope, "/getAlbumInfo", browsing::get_album_info);
	sub_route!(scope, "/getAlbumInfo2", browsing::get_album_info);
	sub_route!(scope, "/getSong", browsing::get_song);

	// Playlists
	sub_route!(scope, "/getPlaylists", playlists::get_playlists);
	sub_route!(scope, "/getPlaylist", playlists::get_playlist);
	sub_route!(scope, "/createPlaylist", playlists::create_playlist);
	sub_route!(scope, "/deletePlaylist", playlists::delete_playlist);
	sub_route!(scope, "/updatePlaylist", playlists::update_playlist);

	// Media (excluding getCoverArt which is public)
	sub_route!(scope, "/stream", media::stream);
	sub_route!(scope, "/download", media::download);
	sub_route!(scope, "/getLyrics", media::get_lyrics);
	sub_route!(scope, "/getLyricsBySongId", media::get_lyrics_by_song_id);

	// User
	sub_route!(scope, "/getUser", user::get_user);
	sub_route!(scope, "/getUsers", user::get_users);
	sub_route!(scope, "/getAvatar", user::get_avatar);

	// Starred
	sub_route!(scope, "/getStarred", starred::get_starred);
	sub_route!(scope, "/getStarred2", starred::get_starred);
	sub_route!(scope, "/star", starred::star);
	sub_route!(scope, "/unstar", starred::unstar);

	// Interaction
	sub_route!(scope, "/setRating", interaction::set_rating);
	sub_route!(scope, "/scrobble", interaction::scrobble);
	sub_route!(scope, "/reportPlayback", report_playback::report_playback);
	sub_route!(scope, "/getNowPlaying", now_playing::get_now_playing);
	sub_route!(scope, "/getBookmarks", bookmarks::get_bookmarks);
	sub_route!(scope, "/createBookmark", bookmarks::create_bookmark);
	sub_route!(scope, "/deleteBookmark", bookmarks::delete_bookmark);
	sub_route!(scope, "/getQueue", interaction::get_play_queue);
	sub_route!(scope, "/saveQueue", interaction::save_play_queue);
	sub_route!(scope, "/getPlayQueue", interaction::get_play_queue);
	sub_route!(scope, "/savePlayQueue", interaction::save_play_queue);
	sub_route!(
		scope,
		"/getPlayQueueByIndex",
		interaction::get_play_queue_by_index
	);
	sub_route!(
		scope,
		"/savePlayQueueByIndex",
		interaction::save_play_queue_by_index
	);

	cfg.service(scope);
}

#[cfg(test)]
mod tests {
	use super::*;
	use actix_web::{App, http::StatusCode, http::header, test};
	use std::net::{IpAddr, Ipv4Addr, SocketAddr};

	#[actix_web::test]
	async fn extension_discovery_works_before_login() {
		let app = test::init_service(App::new().configure(config)).await;
		for req in [
			test::TestRequest::get().uri("/rest/getOpenSubsonicExtensions.view?f=json"),
			test::TestRequest::get().uri("/rest/getOpenSubsonicExtensions?u=expired&f=json"),
			test::TestRequest::post()
				.uri("/rest/getOpenSubsonicExtensions")
				.insert_header((header::CONTENT_TYPE, "application/x-www-form-urlencoded"))
				.set_payload("f=json"),
			test::TestRequest::post()
				.uri("/rest/getOpenSubsonicExtensions.view")
				.insert_header((header::CONTENT_TYPE, "application/x-www-form-urlencoded"))
				.set_payload("u=alice&p=wrong&f=json"),
		] {
			let body: serde_json::Value =
				test::call_and_read_body_json(&app, req.to_request()).await;
			assert_eq!(body["subsonic-response"]["status"], "ok");
			assert!(body["subsonic-response"]["openSubsonicExtensions"].is_array());
		}
	}

	#[actix_web::test]
	async fn sub_routes_accept_both_get_and_post() {
		let app = test::init_service(App::new().configure(config)).await;
		let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77)), 8080);

		for uri in [
			"/rest/ping?f=json",
			"/rest/ping.view?f=json",
			"/rest/getLicense?f=json",
			"/rest/tokenInfo?f=json",
		] {
			let get_req = test::TestRequest::get()
				.uri(uri)
				.peer_addr(peer)
				.to_request();
			let get_res = test::call_service(&app, get_req).await;
			assert_eq!(get_res.status(), StatusCode::OK, "GET failed for {uri}");

			let post_req = test::TestRequest::post()
				.uri(uri)
				.peer_addr(peer)
				.insert_header((header::CONTENT_TYPE, "application/x-www-form-urlencoded"))
				.set_payload("u=alice&p=wrong")
				.to_request();
			let post_res = test::call_service(&app, post_req).await;
			assert_eq!(post_res.status(), StatusCode::OK, "POST failed for {uri}");
			let json_val: serde_json::Value = test::read_body_json(post_res).await;
			assert_eq!(json_val["subsonic-response"]["error"]["code"], 40);
		}
	}
}
