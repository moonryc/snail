-- Disposable synthetic catalog for the public array-membership example.
CREATE TABLE orders (id int PRIMARY KEY, label text NOT NULL);
INSERT INTO orders
SELECT i, 'sample-' || i
FROM generate_series(1, 20000) AS i;
