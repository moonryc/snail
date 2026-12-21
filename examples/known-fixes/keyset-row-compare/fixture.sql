DROP TABLE IF EXISTS page_entries;
CREATE TABLE page_entries (a int NOT NULL, b int NOT NULL, c int NOT NULL, optional_key int) WITH (autovacuum_enabled = false);
CREATE INDEX page_entries_cursor ON page_entries (a, b, c);
INSERT INTO page_entries SELECT i / 1000, i % 1000, i % 7, NULL::int FROM generate_series(1,120000) AS i;
