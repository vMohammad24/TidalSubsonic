ALTER TABLE user_listenbrainz_links
    ADD COLUMN IF NOT EXISTS scrobble_enabled BOOLEAN NOT NULL DEFAULT TRUE;
