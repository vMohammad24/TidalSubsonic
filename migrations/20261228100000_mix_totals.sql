CREATE TABLE mix_totals (
	tidal_user_id VARCHAR(255) NOT NULL REFERENCES tidal_tokens (tidal_user_id) ON DELETE CASCADE,
	country TEXT NOT NULL,
	ids TEXT[] NOT NULL CHECK ('' <> ALL (ids)),
	last_updated TEXT[] NOT NULL CHECK ('' <> ALL (last_updated)),
	song_counts INTEGER[] NOT NULL CHECK (0 < ALL (song_counts)),
	durations BIGINT[] NOT NULL CHECK (0 < ALL (durations)),
	CHECK (cardinality(ids) = cardinality(last_updated)
		AND cardinality(ids) = cardinality(song_counts)
		AND cardinality(ids) = cardinality(durations)),
	PRIMARY KEY (tidal_user_id, country)
);
