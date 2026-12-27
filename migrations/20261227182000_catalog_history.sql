CREATE TABLE ratings (
	username VARCHAR(255) NOT NULL REFERENCES subsonic_users (username) ON DELETE CASCADE,
	kind SMALLINT NOT NULL CHECK (kind BETWEEN 0 AND 2),
	entity_id BIGINT NOT NULL CHECK (entity_id > 0),
	rating SMALLINT NOT NULL CHECK (rating BETWEEN 1 AND 5),
	PRIMARY KEY (username, kind, entity_id)
);

CREATE INDEX ratings_by_item ON ratings (kind, entity_id) INCLUDE (username, rating);

ALTER TABLE scrobbles
	ADD COLUMN album_id BIGINT,
	ADD COLUMN artist_id BIGINT;

CREATE INDEX submitted_tracks ON scrobbles (username, track_id, played_at) WHERE submission;
CREATE INDEX submitted_albums ON scrobbles (username, album_id, played_at)
	WHERE submission AND album_id IS NOT NULL;
CREATE INDEX submitted_artists ON scrobbles (username, artist_id, played_at)
	WHERE submission AND artist_id IS NOT NULL;
