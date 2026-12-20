# public-offset-keyset

Self-written public SQL example using synthetic event timestamps and identifiers; no application schema or data.

## Setup and run

Use an unused local port for a disposable PostgreSQL 18 container (this example uses `55439`):

```sh
DOCKER=${DOCKER:-docker}
$DOCKER run --rm -d --name snail-examples -p 127.0.0.1:55439:5432 \
  -e POSTGRES_PASSWORD=fixture_only postgres:18-bookworm
export SNAIL_PG_URL=postgres://postgres:fixture_only@127.0.0.1:55439/postgres
for attempt in $(seq 1 60); do
  if $DOCKER exec snail-examples pg_isready -h 127.0.0.1 -p 5432 >/dev/null 2>&1; then break; fi
  if [ "$attempt" -eq 60 ]; then echo "PostgreSQL did not become ready within 60 seconds" >&2; exit 1; fi
  sleep 1
done
./target/release/snail --workdir /tmp/snail-public-offset --pg-url "$SNAIL_PG_URL" \
  pg-template --template snail_tpl_public_offset --from examples/known-fixes/public-offset-keyset/fixture.sql
$DOCKER exec snail-examples psql -U postgres -d snail_tpl_public_offset \
  -c 'VACUUM ANALYZE events'
./target/release/snail --workdir /tmp/snail-public-offset --mode quick \
  --pg-url "$SNAIL_PG_URL" < examples/known-fixes/public-offset-keyset/manifest.json
$DOCKER stop snail-examples
rm -rf /tmp/snail-public-offset
```

Expected winner: `rewrite`, when measured. The baseline counts earlier `(ts,id)` keys and then applies OFFSET; the alternative directly seeks from the supplied complete composite cursor. Its intentionally wrong sibling checks only `ts`, losing the ID tie-breaker and therefore must fail equality.

No current known-fix rule recognizes this shape: `offset-keyset` only handles a single-table query ordered by a declared unique non-null key with a literal LIMIT and OFFSET. Here the boundary is a caller-provided composite timestamp/ID cursor and timestamps can tie. The real cursor form is appropriate only when the caller has that cursor. Quick timing is exploratory; a correct rewrite passing equality matters even if it loses a timing race.
