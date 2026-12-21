# public-offset-keyset

Self-written public SQL example using synthetic event timestamps and identifiers; no application schema or data.

## Setup and run

Run these commands from the repository root.

Use your own disposable PostgreSQL 18 container, bound only to localhost:

Port 55440 must be free; for parallel runs use another host port and the matching URL.

```sh
(
DOCKER=${DOCKER:-docker}
CONTAINER_NAME="snail-example-$$"
$DOCKER inspect "$CONTAINER_NAME" >/dev/null 2>&1 && { echo "$CONTAINER_NAME already exists; pick another name/port" >&2; exit 1; }
$DOCKER run --rm -d --name "$CONTAINER_NAME" -p 127.0.0.1:55440:5432 \
  -e POSTGRES_PASSWORD=fixture_only postgres:18-bookworm || exit 1
trap '$DOCKER stop "$CONTAINER_NAME" >/dev/null 2>&1' EXIT
export SNAIL_PG_URL=postgres://postgres:fixture_only@127.0.0.1:55440/postgres
for attempt in $(seq 1 60); do
  if $DOCKER exec "$CONTAINER_NAME" pg_isready -h 127.0.0.1 -p 5432 >/dev/null 2>&1; then break; fi
  if [ "$attempt" -eq 60 ]; then echo "PostgreSQL did not become ready after 60 attempts" >&2; exit 1; fi
  sleep 1
done
./target/release/snail --workdir ./.snail-work/public-offset-keyset --pg-url "$SNAIL_PG_URL" \
  pg-template --template snail_tpl_public_offset --from examples/known-fixes/public-offset-keyset/fixture.sql
$DOCKER exec "$CONTAINER_NAME" psql -U postgres -d snail_tpl_public_offset \
  -c 'VACUUM ANALYZE events'
./target/release/snail --workdir ./.snail-work/public-offset-keyset --mode quick \
  --pg-url "$SNAIL_PG_URL" < examples/known-fixes/public-offset-keyset/manifest.json
rm -rf ./.snail-work/public-offset-keyset
)
```

Expected winner: `rewrite`, when measured. The baseline counts earlier `(ts,id)` keys and then applies OFFSET; the alternative directly seeks from the supplied complete composite cursor. Its intentionally wrong sibling checks only `ts`, losing the ID tie-breaker and therefore must fail equality.

No current known-fix rule recognizes this shape: `offset-keyset` only handles a single-table query ordered by a declared unique non-null key with a literal LIMIT and OFFSET. Here the boundary is a caller-provided composite timestamp/ID cursor and timestamps can tie. The real cursor form is appropriate only when the caller has that cursor. Quick timing is exploratory; a correct rewrite passing equality matters even if it loses a timing race.
