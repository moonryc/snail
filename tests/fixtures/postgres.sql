-- Immutable throwaway fixtures: avoid background-maintenance connections during cloning.
-- Each scratch run still performs its explicit ANALYZE before checks/timing.
-- Self-written public test data, no imported schema or employer data.
CREATE TABLE customers (id integer PRIMARY KEY, label text) WITH (autovacuum_enabled=false);
INSERT INTO customers
SELECT n, CASE WHEN n % 7 = 0 THEN NULL ELSE 'group-' || (n % 5)::text END
FROM generate_series(1,100) n;
CREATE TABLE orders (id integer PRIMARY KEY, customer_id integer NOT NULL, amount bigint) WITH (autovacuum_enabled=false);
INSERT INTO orders
SELECT n, 1 + (n % 100), CASE WHEN n % 11 = 0 THEN NULL ELSE (n % 500)::bigint END
FROM generate_series(1,100000) n;
-- Deliberately no customer_id index: expose repeated correlated scans.
CREATE TABLE empty_data (id integer) WITH (autovacuum_enabled=false);
CREATE TABLE typed_data (n numeric(10,2)) WITH (autovacuum_enabled=false);
INSERT INTO typed_data VALUES (1.00);
-- Inheritance is refused: descendants could hide uninspected constraints.
CREATE TABLE inherited_data (id integer) WITH (autovacuum_enabled=false);
CREATE TABLE inherited_child () INHERITS (inherited_data) WITH (autovacuum_enabled=false);
INSERT INTO inherited_child VALUES (1);
