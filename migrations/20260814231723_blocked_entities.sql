CREATE TYPE blocked_entity_kind AS ENUM ('artist', 'album', 'track');

CREATE TABLE blocked_entities (
	username VARCHAR(255) NOT NULL,
	entity_kind blocked_entity_kind NOT NULL,
	entity_id TEXT NOT NULL,
	display_name TEXT,
	subtitle TEXT,
	image_url TEXT,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	PRIMARY KEY (username, entity_kind, entity_id),
	FOREIGN KEY (username) REFERENCES subsonic_users (username) ON DELETE CASCADE
);

CREATE INDEX idx_blocked_entities_username_created_at
	ON blocked_entities (username, created_at DESC);

CREATE TABLE portal_sessions (
	token_hash TEXT PRIMARY KEY,
	username VARCHAR(255) NOT NULL,
	expires_at TIMESTAMPTZ NOT NULL,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	FOREIGN KEY (username) REFERENCES subsonic_users (username) ON DELETE CASCADE
);

CREATE INDEX idx_portal_sessions_expires_at ON portal_sessions (expires_at);
