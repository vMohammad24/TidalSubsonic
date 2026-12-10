DROP TABLE IF EXISTS user_lastfm_links;

CREATE TABLE IF NOT EXISTS user_listenbrainz_links (
    subsonic_username VARCHAR(255) PRIMARY KEY,
    listenbrainz_token TEXT NOT NULL,
    listenbrainz_username VARCHAR(255) NOT NULL,
    FOREIGN KEY (subsonic_username) REFERENCES subsonic_users (username) ON DELETE CASCADE
);
