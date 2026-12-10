# TidalSubSonic

This is an open-source verison of an old project of mine, based on the Subsonic music server API structure, but only uses Tidal as it's source of music.

## Features

### Core
*   **Amazing Client Support:** works with almost any client (create an issue if not supported) (e.g., Symfonium, Novic, Feishin).
*   **Complete Library:** Browse your Tidal library natively as if it were a local Subsonic server. Supports fetching artists, albums, top songs, and similar tracks.
*   **Playlists:** almost full (you cant add tracks currently) support for playlists, automatically synchronized with your Tidal account.
*   **Favorites:** star or unstar any album/track/artist from your Subsonic client and have them instantly reflect in your Tidal favorites.

### Playback
*   **Lossless & HI-Res Streaming:** extracts high-quality audio streams (flac/m4a) directly from Tidal, supporting dolby atmos tracks.
*   **Media Downloading:** download any number of tracks without consuming any storage (on the fly zip for albums, direct stream for tracks).
*   **Lyrics:** fetches and serves synchronized or static lyrics directly from Tidal to your Subsonic client.
*   **Caching:** Built with `moka` to aggressively cache API responses, album metadata, and track information, drastically reducing Tidal API limits and ensuring BLAZINGLY-fast client load times.

### Integrations
*   **ListenBrainz:** link your ListenBrainz account via user token in the User Portal (`/portal`) to submit now-playing/listens and generate dynamic, personalized Subsonic feeds (Random, Recent, Frequent, and Newest albums) based on your listening history. Set `LISTENBRAINZ_API_URL` to use a custom or self-hosted ListenBrainz-compatible server.
*   **Prometheus:** set `PROMETHEUS_ENABLED=true` to run a separate metrics server at `http://127.0.0.1:9090/metrics`. Set `PROMETHEUS_PORT` to change its port.

Prometheus exports the following service-specific metric families:

- HTTP: `tss_http_requests_total`, `tss_http_requests_duration_seconds`
- Tidal: `tss_tidal_requests_total`, `tss_tidal_request_duration_seconds`, `tss_tidal_errors_total`, `tss_tidal_requests_in_flight`, `tss_tidal_auth_refreshes_total`
- Playback: `tss_playback_active_streams`, `tss_playback_requests_total`, `tss_playback_bytes_total`, `tss_playback_startup_duration_seconds`
- Cache: `tss_cache_accesses_total`, `tss_cache_entries`, `tss_cache_evictions_total`
- Authentication: `tss_subsonic_auth_attempts_total`
- State: `tss_tidal_clients_loaded`
- Process (Linux): `process_cpu_seconds_total`, `process_resident_memory_bytes`, `process_virtual_memory_bytes`, `process_open_fds`, `process_max_fds`, `process_start_time_seconds`, `process_threads`

### User Management
*   **Multi-User Sharing:** create multiple Subsonic user profiles that all piggyback off a single linked Tidal master account (having the ability to share your account with friends).
*   **Data Export:** supports exporting all of your users' data for backup or migration to a new instance.
*   **Authentication:** secure user authentication with full encryption of tidal tokens (access/refresh) and subsonic user passwords.

When deploying behind a reverse proxy, set `TRUSTED_PROXY_IPS` to a comma-separated list of the
proxy socket IP addresses. Forwarded client addresses are ignored unless the immediate peer is in
this list.

## TODO
- [ ] **Playlists:** implement adding/removing tracks to a tidal playlist.
- [ ] **API Migration:** migrate from old Tidal APIs to the OpenAPI endpoints (mostly just search).
- [ ] **OpenSubsonic Extensions:** implement extensions (`apiKeyAuth`, `songLyrics`, `indexBasedQueue`, `formPost`).
- [x] **Local Playlists/Favorites:** allow toggling favorites & playlists from the local database instead of syncing directly from Tidal (like old tss).
- [x] **Testing:** add unit/integration tests.


## LICENSE
This project is licensed under the GNU Affero General Public License v3.0 (AGPL-3.0). See the [LICENSE](LICENSE) file for details.

## Contributing

Contributions, issues and feature requests are highly welcome and appreciated.

1. Fork the project.

2. Create a branch. You can do this with `git checkout -b feature/myFeature`.

3. Commit your changes. You can do this with `git commit -m 'fix trust'`.
