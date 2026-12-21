# Composite-index keyset pagination

Self-written fixture: `page_entries` has three NOT NULL integer cursor columns,
a nullable optional key, and a composite B-tree on `(a, b, c)`. A deep cursor's
OR predicate can scan and filter a large index prefix; a row comparison lets
PostgreSQL seek directly to the boundary. Bind the same parameters after
adopting the rewrite. No unique-key declaration or parameter adapter is needed.

First start **your own disposable PostgreSQL server** and set `PG_URL` to its
maintenance database URL, following [the SQL setup](../../../docs/sql.md).
Never use a shared/development database. From the repository root:

```sh
cargo build --locked --offline
./target/debug/snail --workdir ./.snail-work/keyset-rows --pg-url "$PG_URL" \
  pg-template --template snail_tpl_keyset_rows \
  --from examples/known-fixes/keyset-row-compare/fixture.sql
./target/debug/snail --workdir ./.snail-work/keyset-rows --pg-url "$PG_URL" \
  --mode precise < examples/known-fixes/keyset-row-compare/manifest.json
# Expected proposal/winner: kf:keyset-row-compare
# WHERE (a, b) > ($1, $2); inspect report.json for verified samples and intervals.
./target/debug/snail --workdir ./.snail-work/keyset-mixed --pg-url "$PG_URL" \
  --mode quick < examples/known-fixes/keyset-row-compare/skip.json
# skipped: comparisons do not all have the same direction
./target/debug/snail --workdir ./.snail-work/keyset-nullable --pg-url "$PG_URL" \
  --mode quick < examples/known-fixes/keyset-row-compare/nullable.json
# skipped: optional_key is not declared NOT NULL in the template schema
```

Stop/remove your disposable server afterward. Precise timings are measured,
not promised on every server. The regression requires a completed precise win
at all three cursor depths, with at least eight samples for both variants and
all correctness/timed-output/post-timing checks. Quick mode is exploratory.

Only same-direction two- or three-column chains with matching ORDER BY qualify.
For inclusive pagination use strict prefixes and an inclusive **final** column:
`a > $1 OR (a = $1 AND b >= $2)` becomes `(a, b) >= ($1, $2)`.
Mirrored operands and descending chains work too. NOT NULL admission is based
on schema, never inferred from sample data or equality with current NULL rows.
See [the full rule contract](../../../docs/known-fixes.md#keyset-row-compare).
