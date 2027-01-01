# TidalSubSonic

An open-source, self-hosted, Subsonic-compatible music server backed by Tidal, written in Rust. A hosted instance is available at [tidal.vmohammad.dev](https://tidal.vmohammad.dev/).

Self-hosting requires an active Tidal account and official Tidal OAuth credentials (`TIDAL_CLIENT_ID`, `TIDAL_CLIENT_SECRET`, and `TIDAL_API_TOKEN`). This repository does not include them, and credentials generated from the Tidal developer dashboard will not work.

This project is independent and is not affiliated with, endorsed by, or sponsored by Tidal. All trademarks belong to their respective owners.

## Features

### Core

- Works with standard Subsonic clients such as Symfonium and Feishin. Open an issue if a client runs into compatibility trouble.
- Browse artists, albums, top songs, similar tracks, and search across Tidal from any Subsonic client.
- Manage local playlists stored in PostgreSQL (create, edit, and delete) or sync playlists and mixes from your Tidal account, toggled per user.
- Star and unstar artists, albums, and tracks, stored locally in PostgreSQL or synced directly with your Tidal favorites, toggled per user.
- Sync play queues (`getPlayQueue`/`savePlayQueue`), ratings, and scrobbles.

### Playback

- Streams lossless and Hi-Res audio (FLAC/M4A) directly from Tidal, including Dolby Atmos tracks.
- Downloads tracks and albums without storing media on disk: single tracks stream directly as FLAC with embedded metadata and cover art, and albums stream as on-the-fly ZIP archives.
- Serves synchronized and static lyrics fetched from Tidal.
- Caches API responses, album metadata, and track details in memory with `moka` to cut down on Tidal API requests and speed up browsing.

### User management and portal

- Share one linked Tidal account across multiple Subsonic user profiles, with per-user toggles for local playlists, local favorites, and Tidal playback event batching.
- Subsonic users can sign in at `/portal` to link or unlink ListenBrainz, toggle ListenBrainz scrobbling on its own, and block or unblock specific artists, albums, or tracks from their Subsonic results.
- Encrypts Tidal OAuth tokens and Subsonic passwords at rest with AES-256-GCM, and lets you export user data for backups or migration.

### Integrations

- ListenBrainz: link a user token in `/portal` to submit now-playing updates and listens, and to generate Random, Recent, Frequent, and Newest album lists. Set `LISTENBRAINZ_API_URL` if you run a custom or self-hosted instance.
- Prometheus: set `PROMETHEUS_ENABLED=true` to expose a localhost metrics server covering HTTP, upstream Tidal requests, playback, cache, auth, and Linux process stats.

## Quick start

### Prerequisites

- PostgreSQL
- Official Tidal OAuth credentials (`TIDAL_CLIENT_ID`, `TIDAL_CLIENT_SECRET`, and `TIDAL_API_TOKEN`)

### 1. Configure environment

Copy the example file and fill in your database URL, Tidal credentials, and secrets:

```bash
cp .env.example .env
```

Generate `ENCRYPTION_KEY` and `SESSION_SECRET`:

```bash
openssl rand -base64 32   # ENCRYPTION_KEY
openssl rand -hex 64      # SESSION_SECRET
```

### 2. Run from source

Make sure PostgreSQL is running and `DATABASE_URL` is set in `.env`, then start the server (migrations run automatically on startup):

```bash
SQLX_OFFLINE=true cargo run --bin tss
```

### 3. Run with Docker or Podman

```bash
docker build -t tss .
docker run --env-file .env -p 3000:3000 tss
```

The container exposes port `3000` and includes a healthcheck against `GET /health`.

### 4. Run with Nix or NixOS

Run the binary, build the OCI image, or enter the dev shell from the flake:

```bash
nix run github:vMohammad24/TidalSubsonic
nix build .#container
nix develop
```

Regular Nix builds run workspace tests that do not need PostgreSQL. On Linux, `nix flake check` runs the full workspace suite with all features against a temporary PostgreSQL instance.

On NixOS, the flake exports `nixosModules.default` with a hardened systemd service:

```nix
{
  services.tss = {
    enable = true;
    host = "127.0.0.1";
    port = 3000;
    logLevel = "info";
    envFile = "/run/secrets/tss-env";
  };
}
```

## First-time setup

1. Open the admin UI at `http://localhost:3000/` (or whichever port you configured) and sign in with your Tidal account.
2. Create Subsonic users and pick their per-user options (local playlists, local favorites, event batching).
3. Point your Subsonic client at your server URL with the username and password you created.
4. Optionally, have users sign in at `/portal` to connect ListenBrainz or block artists, albums, or tracks.

## Configuration

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `DATABASE_URL` | Yes | `postgres://postgres:postgres@localhost:5432/tss` (fallback) | PostgreSQL connection URI; set explicitly in `.env` |
| `TIDAL_CLIENT_ID` | Yes | None | Official Tidal OAuth client ID |
| `TIDAL_CLIENT_SECRET` | Yes | None | Official Tidal OAuth client secret |
| `TIDAL_API_TOKEN` | Yes | None | Tidal API token |
| `ENCRYPTION_KEY` | Yes | None | Base64-encoded 32-byte AES-256-GCM key (`openssl rand -base64 32`) |
| `SESSION_SECRET` | Release | Auto-generated in debug builds | Cookie signing secret (at least 64 chars, `openssl rand -hex 64`) |
| `HOST` | No | `0.0.0.0` (`127.0.0.1` in NixOS module) | Bind address for the HTTP server |
| `PORT` | No | `3000` | Listening port for the HTTP server |
| `RUST_LOG` | No | `info` | `tracing` log filter level |
| `DEFAULT_COUNTRY_CODE` | No | `US` | Default Tidal country code |
| `REQUEST_TIMEOUT_SECS` | No | `15` | Upstream HTTP request timeout in seconds |
| `MAX_HTTP_RETRIES` | No | `3` | Maximum retries for failed upstream HTTP requests |
| `DASH_STREAM_CONCURRENCY` | No | `15` | Maximum concurrent DASH segment requests |
| `CACHE_TTL_SECS` | No | `300` | Cache entry time-to-live in seconds |
| `LISTENBRAINZ_API_URL` | No | `https://api.listenbrainz.org` | ListenBrainz API base URL (override for self-hosted instances) |
| `PROMETHEUS_ENABLED` | No | `false` | Enable metrics server (`1`, `true`, or `yes`) |
| `PROMETHEUS_PORT` | No | `9090` | Listening port for the localhost Prometheus metrics server |
| `TRUSTED_PROXY_IPS` | No | Empty | Comma-separated list of trusted reverse proxy peer IP addresses |

### Reverse proxy

When running behind a reverse proxy, set `TRUSTED_PROXY_IPS` to a comma-separated list of the proxy socket IP addresses. TidalSubSonic ignores forwarded client IP headers unless the immediate peer is in this list. Use `GET /health` for health checks.

### Prometheus metrics

When `PROMETHEUS_ENABLED=true`, a separate metrics server listens on `http://127.0.0.1:9090/metrics` (change the port with `PROMETHEUS_PORT`).

<details>
<summary>Exported metric families</summary>

- HTTP: `tss_http_requests_total`, `tss_http_requests_duration_seconds`
- Tidal: `tss_tidal_requests_total`, `tss_tidal_request_duration_seconds`, `tss_tidal_errors_total`, `tss_tidal_requests_in_flight`, `tss_tidal_auth_refreshes_total`
- Playback: `tss_playback_active_streams`, `tss_playback_requests_total`, `tss_playback_bytes_total`, `tss_playback_startup_duration_seconds`
- Cache: `tss_cache_accesses_total`, `tss_cache_entries`, `tss_cache_evictions_total`
- Authentication: `tss_subsonic_auth_attempts_total`
- State: `tss_tidal_clients_loaded`
- Process (Linux): `process_cpu_seconds_total`, `process_resident_memory_bytes`, `process_virtual_memory_bytes`, `process_open_fds`, `process_max_fds`, `process_start_time_seconds`, `process_threads`

</details>

## Development and contributing

The Cargo workspace has two crates:

- `src/` (`tss`): Actix-Web HTTP server, Subsonic API translation, web UI, and PostgreSQL persistence.
- [`crates/tss-tidal/`](crates/tss-tidal): Standalone, framework-neutral Tidal client crate (with an optional `actix-web` feature).

Before opening a pull request, run:

```bash
cargo fmt --all
SQLX_OFFLINE=true cargo clippy --workspace --all-targets --all-features -- -D warnings
SQLX_OFFLINE=true cargo test --workspace --all-features
cargo test -p tss-tidal --no-default-features
```

Issues and pull requests are welcome.

## License

Licensed under the GNU Affero General Public License v3.0 (AGPL-3.0). See [LICENSE](LICENSE) for details.
