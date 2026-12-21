CREATE TABLE parents (id integer PRIMARY KEY) WITH (autovacuum_enabled=false);
CREATE TABLE children (id integer PRIMARY KEY, parent_id integer NOT NULL) WITH (autovacuum_enabled=false);
INSERT INTO parents SELECT generate_series(1,5);
INSERT INTO children SELECT id,id FROM parents;
