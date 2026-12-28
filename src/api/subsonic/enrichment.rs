mod catalog;
mod fields;
mod read_ahead;
mod visit;

use super::mapping::{apply_cached_playback, format_date};
use super::middleware::SubsonicContext;
use super::models::{
	Album, Artist, ArtistNode, Directory, ItemStats, Song, SubsonicResponseWrapper,
};
use crate::db::library::{ItemKind, ItemState};
use crate::tidal::api::{OPENAPI_PAGE_SIZE, TidalApi};
pub(super) use catalog::{MAX_IDS_PER_KIND, SearchPreview};
use fields::Fields;
pub(super) use read_ahead::remember_albums;
use std::borrow::BorrowMut;
use std::collections::HashMap;
use visit::Visit;

pub(super) fn tidal_api(session: std::sync::Arc<crate::tidal::session::Session>) -> TidalApi {
	TidalApi::with_track_metadata(session, false, Some(catalog::remember_track))
		.with_artist_roles(catalog::remember_artist_roles)
}

pub(super) fn prime_album_list(
	ctx: &SubsonicContext,
	ids: &[i64],
) -> Option<catalog::AlbumListPrefetch> {
	prime_albums(ctx, ids.iter().copied())
}

pub(super) fn prime_library(
	ctx: &SubsonicContext,
	kind: ItemKind,
	ids: impl Iterator<Item = i64>,
) -> Option<catalog::AlbumListPrefetch> {
	ctx.db.as_ref()?;
	catalog::prime_items(ctx, kind, ids)
}

pub(super) fn prime_albums(
	ctx: &SubsonicContext,
	ids: impl ExactSizeIterator<Item = i64>,
) -> Option<catalog::AlbumListPrefetch> {
	if ctx.db.is_none() || !ctx.visibility.is_empty() {
		return None;
	}
	catalog::prime_album_list(ctx, ids)
}

pub(super) async fn prime_album(ctx: &SubsonicContext, album_id: i64) {
	if ctx.db.is_some() && ctx.visibility.is_empty() {
		read_ahead::observe(ctx, album_id);
		catalog::prime_album(ctx, album_id).await;
	}
}

type Key = (ItemKind, i64);
const KINDS: [ItemKind; 3] = [ItemKind::Song, ItemKind::Album, ItemKind::Artist];

enum Item<'a> {
	Song(&'a mut Song),
	Album(&'a mut Album),
	Artist(&'a mut Artist),
	ArtistNode(&'a mut ArtistNode),
	Directory(&'a mut Directory),
}

impl Item<'_> {
	fn key(&self) -> Option<Key> {
		let (kind, id) = match self {
			Self::Song(song) => (ItemKind::Song, song.id.as_str()),
			Self::Album(album) => (ItemKind::Album, album.id.as_str()),
			Self::Artist(artist) => (ItemKind::Artist, artist.id.as_str()),
			Self::ArtistNode(artist) => (ItemKind::Artist, artist.id.as_str()),
			Self::Directory(dir) if dir.song_count.is_some() => (ItemKind::Album, dir.id.as_ref()),
			Self::Directory(dir) if dir.album_count.is_some() => {
				(ItemKind::Artist, dir.id.as_ref())
			}
			Self::Directory(_) => return None,
		};
		Some((kind, id.parse::<i64>().ok().filter(|id| *id > 0)?))
	}

	fn starred(&mut self) -> &mut Option<String> {
		match self {
			Self::Song(song) => &mut song.starred,
			Self::Album(album) => &mut album.starred,
			Self::Artist(artist) => &mut artist.starred,
			Self::ArtistNode(node) => &mut node.starred,
			Self::Directory(dir) => &mut dir.starred,
		}
	}

	fn apply(self, api: &TidalApi, id: i64, state: Option<&ItemState>, fields: Option<&Fields>) {
		let stats = match self {
			Self::Song(song) => {
				apply_cached_playback(song, api, id);
				if let Some(fields) = fields {
					fields.song(song);
				}
				&mut song.stats
			}
			Self::Album(album) => {
				if let Some(fields) = fields {
					fields.album(album);
				}
				&mut album.stats
			}
			Self::Artist(artist) => {
				if let Some(fields) = fields {
					fields.artist(artist);
				}
				&mut artist.stats
			}
			Self::ArtistNode(node) => &mut node.stats,
			Self::Directory(dir) => &mut dir.stats,
		};
		if let Some(state) = state {
			*stats = ItemStats {
				user_rating: state.rating,
				average_rating: state.average_rating,
				play_count: state.play_count,
				played: state.played,
				bookmark_position: state.bookmark,
			};
		}
	}
}

#[derive(Default)]
struct Ids {
	history: [Vec<i64>; KINDS.len()],
	needs_catalog: [bool; KINDS.len()],
	needs_starred: [bool; KINDS.len()],
}

impl Ids {
	fn collect(response: &mut SubsonicResponseWrapper) -> Self {
		let mut ids = Self::default();
		response.response.visit(&mut |mut item| {
			if let Some((kind, id)) = item.key() {
				let index = kind as usize;
				ids.history[index].push(id);
				ids.needs_starred[index] |= item.starred().is_none();
				ids.needs_catalog[index] |=
					matches!(item, Item::Song(_) | Item::Album(_) | Item::Artist(_));
			}
		});
		ids.normalized()
	}

	fn normalized(mut self) -> Self {
		for group in &mut self.history {
			group.retain(|id| *id > 0);
			group.sort_unstable();
			group.dedup();
		}
		self
	}

	fn catalog_items(history: [Vec<i64>; 3]) -> Self {
		let present = history.each_ref().map(|group| !group.is_empty());
		Self {
			history,
			needs_catalog: present,
			needs_starred: present,
		}
		.normalized()
	}

	fn catalog(&self, kind: ItemKind) -> &[i64] {
		let index = kind as usize;
		if self.needs_catalog[index] {
			&self.history[index]
		} else {
			&[]
		}
	}
}

impl SubsonicResponseWrapper {
	pub(super) async fn enrich(&mut self, ctx: &SubsonicContext) {
		self.enrich_search(ctx, None).await;
	}

	pub(super) async fn enrich_search(
		&mut self,
		ctx: &SubsonicContext,
		preview: Option<&SearchPreview<'_>>,
	) {
		if ctx.db.is_none() {
			return;
		}
		let ids = Ids::collect(self);
		let request = if let Some(preview) = preview {
			catalog::Request::Search(preview)
		} else if self.response.album_list.is_some() || self.response.album_list2.is_some() {
			catalog::Request::AlbumList
		} else if !ctx.use_playlists
			&& self.response.playlist.as_ref().is_some_and(|list| {
				list.song_count > OPENAPI_PAGE_SIZE as i32 && !list.id.starts_with("v2_")
			}) {
			catalog::Request::Playlist
		} else {
			catalog::Request::Detail
		};
		enrich_items(ctx, ids, request, || self).await;
	}
}

pub(super) async fn detail(
	ctx: &SubsonicContext,
	history: [Vec<i64>; 3],
	render: impl FnOnce() -> SubsonicResponseWrapper,
) -> SubsonicResponseWrapper {
	enrich_items(
		ctx,
		Ids::catalog_items(history),
		catalog::Request::Detail,
		render,
	)
	.await
}

async fn enrich_items<R: BorrowMut<SubsonicResponseWrapper>>(
	ctx: &SubsonicContext,
	ids: Ids,
	request: catalog::Request<'_, '_>,
	render: impl FnOnce() -> R,
) -> R {
	let Some(db) = &ctx.db else { return render() };
	if ids.history.iter().all(Vec::is_empty) {
		return render();
	}
	let [songs, albums, artists] = &ids.history;
	let pending = ctx.favorites_were_pending() && ids.needs_starred.contains(&true);
	let reads = pending
		.then(|| ctx.tidal_api.pending_favorite_reads())
		.flatten();
	let dates = async {
		let reads = reads.as_ref()?;
		let [tracks, albums, artists] = KINDS.map(|kind| {
			let i = kind as usize;
			if ids.needs_starred[i] {
				ids.history[i].as_slice()
			} else {
				&[]
			}
		});
		Some(
			reads
				.pending_dates(
					tracks,
					albums,
					artists,
					std::time::Duration::from_millis(750),
				)
				.await,
		)
	};
	let (state, catalog, dates) = tokio::join!(
		db.item_state(&ctx.user, songs, albums, artists),
		catalog::load(ctx, &ids, request),
		dates,
	);
	let states = match state {
		Ok(rows) => rows
			.into_iter()
			.map(|row| ((row.kind, row.id), row))
			.collect::<HashMap<_, _>>(),
		Err(error) => {
			tracing::warn!(%error, "Could not load library history");
			HashMap::new()
		}
	};
	let mut result = render();
	let lookup = pending.then(|| ctx.starred_lookup());
	let ready = lookup.as_ref().map(|lookup| lookup.read());
	let dates = dates.filter(|_| reads.as_ref().is_some_and(|reads| reads.is_current()));
	result.borrow_mut().response.visit(&mut |mut item| {
		if let Some(key) = item.key() {
			if pending
				&& item.starred().is_none()
				&& let Some(date) = dates
					.as_ref()
					.and_then(|dates| dates[key.0 as usize].get(&key.1).copied())
					.or_else(|| ready.as_ref()?.get(key.1))
			{
				*item.starred() = Some(format_date(Some(date)));
			}
			item.apply(&ctx.tidal_api, key.1, states.get(&key), catalog.get(&key));
		}
	});
	result
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::api::subsonic::middleware::SubsonicContextInner;
	use crate::api::subsonic::models::Child;
	use crate::api::subsonic::response::serialize_subsonic_json_into;
	use crate::db::DbManager;
	use crate::tidal::session::{Session, SessionOptions};
	use actix_web::web;
	use std::sync::Arc;

	#[test]
	fn detail_lookups_keep_positive_unique_ids_by_kind() {
		let ids = Ids::catalog_items([vec![9, 1, 0, 9, -1], vec![1], vec![]]);
		assert_eq!(ids.catalog(ItemKind::Song), [1, 9]);
		assert_eq!(ids.catalog(ItemKind::Album), [1]);
		assert!(ids.catalog(ItemKind::Artist).is_empty());
	}

	#[test]
	fn directory_artists_need_history_but_only_album_children_need_catalog_data() {
		let mut resp = SubsonicResponseWrapper::ok();
		let artist = Artist {
			id: "15".into(),
			..Default::default()
		};
		resp.response.directory = Some(Directory {
			id: "1".into(),
			child: Some(vec![Child::from_artist(artist, "1")]),
			..Default::default()
		});
		let root = Ids::collect(&mut resp);
		assert_eq!(root.history[ItemKind::Artist as usize], [15]);
		assert!(KINDS.iter().all(|&kind| root.catalog(kind).is_empty()));

		let album = Album {
			id: "42".into(),
			..Default::default()
		};
		resp.response.directory = Some(Directory {
			id: "15".into(),
			album_count: Some(1),
			child: Some(vec![Child::from_album(album, "15")]),
			..Default::default()
		});
		let folder = Ids::collect(&mut resp);
		assert_eq!(folder.history[ItemKind::Artist as usize], [15]);
		assert!(folder.catalog(ItemKind::Artist).is_empty());
		assert_eq!(folder.catalog(ItemKind::Album), [42]);
	}

	#[sqlx::test]
	async fn favorites_published_between_mapping_and_enrichment_fill_missing_dates_only(
		pool: sqlx::PgPool,
	) {
		let user_id = 993044;
		let mut session = Session::new(SessionOptions::default(), None);
		session.user_id = Some(user_id);
		let ctx = SubsonicContext::new(SubsonicContextInner {
			user: "listener".into(),
			format: "json",
			tidal_api: TidalApi::new(Arc::new(session), false),
			db: Some(web::Data::new(DbManager { pool })),
			use_playlists: false,
			use_favorites: false,
			use_event_batch: false,
			visibility: Default::default(),
		});
		let mut resp = SubsonicResponseWrapper::ok();
		resp.response.directory = Some(Directory {
			id: "42".into(),
			song_count: Some(1),
			..Default::default()
		});
		crate::tidal::favorites::set_favorites_map(
			user_id,
			HashMap::from([(42, "2025-12-07T10:12:14Z".into())]),
		);
		resp.enrich(&ctx).await;
		let dir = resp.response.directory.as_mut().expect("directory");
		assert_eq!(dir.starred.as_deref(), Some("2025-12-07T10:12:14+00:00"));
		dir.starred = Some("existing".into());
		resp.enrich(&ctx).await;
		assert_eq!(
			resp.response
				.directory
				.expect("directory")
				.starred
				.as_deref(),
			Some("existing")
		);
	}

	#[sqlx::test]
	async fn nested_entries_reuse_history_without_changing_order(
		pool: sqlx::PgPool,
	) -> Result<(), Box<dyn std::error::Error>> {
		let db = web::Data::new(DbManager { pool });
		sqlx::query("INSERT INTO tidal_tokens (tidal_user_id) VALUES ('23')")
			.execute(&db.pool)
			.await?;
		db.create_user("listener", "23", None, true, true, false)
			.await?;
		db.set_rating("listener", ItemKind::Song, 42, 3).await?;
		db.set_rating("listener", ItemKind::Album, 42, 5).await?;
		db.save_bookmark("listener", "42", 1337, "test").await?;
		db.record_scrobble("listener", "42", chrono::Utc::now(), true)
			.await?;
		let session = Arc::new(Session::new(SessionOptions::default(), None));
		let ctx = SubsonicContext::new(SubsonicContextInner {
			user: "listener".into(),
			format: "json",
			tidal_api: TidalApi::new(session, false),
			db: Some(db),
			use_playlists: true,
			use_favorites: true,
			use_event_batch: false,
			visibility: Default::default(),
		});
		let mut resp = SubsonicResponseWrapper::ok();
		let song = |id: &str| {
			Child::from_song(
				Song {
					id: id.into(),
					..Default::default()
				},
				"42",
			)
		};
		resp.response.directory = Some(Directory {
			id: "42".into(),
			song_count: Some(3),
			child: Some(vec![song("42"), song("15"), song("42")]),
			..Default::default()
		});
		let ids = Ids::collect(&mut resp);
		assert_eq!(ids.history, [vec![15, 42], vec![42], vec![]]);
		assert!(ids.catalog(ItemKind::Album).is_empty());
		assert_eq!(ids.catalog(ItemKind::Song), [15, 42]);
		resp.enrich(&ctx).await;
		let mut json = Vec::new();
		serialize_subsonic_json_into(&resp, &mut json)?;
		let parsed: serde_json::Value = serde_json::from_slice(&json)?;
		let dir = &parsed["subsonic-response"]["directory"];
		assert_eq!(dir["userRating"], 5);
		let songs = &dir["child"];
		assert_eq!(songs[0]["userRating"], 3);
		assert_eq!(songs[0]["playCount"], 1);
		assert!(songs[0]["played"].is_string());
		assert_eq!(songs[0]["bookmarkPosition"], 1337);
		assert_eq!(songs[0], songs[2]);
		assert_eq!(songs[1]["id"], "15");
		assert!(songs[1].get("userRating").is_none());
		let xml = quick_xml::se::to_string(&resp.response)?;
		assert_eq!(xml.matches(r#"bookmarkPosition="1337""#).count(), 2);
		assert_eq!(xml.matches(r#"playCount="1""#).count(), 2);
		Ok(())
	}
}
