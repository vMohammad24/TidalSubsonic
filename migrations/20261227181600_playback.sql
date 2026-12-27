ALTER TABLE play_queues
	ADD COLUMN current_index INTEGER CHECK (current_index >= 0),
	ADD COLUMN changed_by TEXT NOT NULL DEFAULT '';

UPDATE play_queues
SET current_index = array_position(track_ids, current_track_id::text) - 1
WHERE current_track_id IS NOT NULL;

CREATE TABLE bookmarks (
	username VARCHAR(255) NOT NULL REFERENCES subsonic_users (username) ON DELETE CASCADE,
	track_id VARCHAR(255) NOT NULL,
	position_ms BIGINT NOT NULL CHECK (position_ms >= 0),
	comment TEXT NOT NULL DEFAULT '',
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	PRIMARY KEY (username, track_id)
);
