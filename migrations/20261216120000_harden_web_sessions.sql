TRUNCATE TABLE web_sessions;

ALTER TABLE web_sessions
	ADD COLUMN IF NOT EXISTS created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ NOT NULL DEFAULT (NOW() + INTERVAL '30 days');

DELETE FROM web_sessions
WHERE tidal_user_id NOT IN (SELECT tidal_user_id FROM tidal_tokens);

ALTER TABLE web_sessions
	ADD CONSTRAINT fk_web_sessions_tidal_user
	FOREIGN KEY (tidal_user_id) REFERENCES tidal_tokens (tidal_user_id) ON DELETE CASCADE;

CREATE INDEX IF NOT EXISTS idx_web_sessions_expires_at ON web_sessions (expires_at);
CREATE INDEX IF NOT EXISTS idx_web_sessions_tidal_user_id ON web_sessions (tidal_user_id);
