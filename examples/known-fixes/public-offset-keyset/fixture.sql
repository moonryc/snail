-- Public synthetic event stream. Many rows share a timestamp; id breaks ties.
CREATE TABLE events (
  id bigint PRIMARY KEY,
  ts timestamptz NOT NULL,
  detail text NOT NULL
);
INSERT INTO events
SELECT i * 2, timestamptz '2025-01-01 00:00:00+00', 'synthetic-event'
FROM generate_series(1, 20000) AS i;
CREATE INDEX events_ts_id_idx ON events (ts, id);
