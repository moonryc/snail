# public-long-in-any

Self-written SQL example: test public integer ID arrays at 100- and 4,000-ID scales against a small synthetic catalog. No application data is used.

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
# Wait until this succeeds, then load the public fixture into the named template.
for attempt in $(seq 1 60); do
  if $DOCKER exec "$CONTAINER_NAME" pg_isready -h 127.0.0.1 -p 5432 >/dev/null 2>&1; then break; fi
  if [ "$attempt" -eq 60 ]; then echo "PostgreSQL did not become ready after 60 attempts" >&2; exit 1; fi
  sleep 1
done
./target/release/snail --workdir ./.snail-work/public-long-in-any --pg-url "$SNAIL_PG_URL" \
  pg-template --template snail_tpl_public_long_in_any_v2 \
  --from examples/known-fixes/public-long-in-any/fixture.sql
./target/release/snail --workdir ./.snail-work/public-long-in-any --mode quick \
  --pg-url "$SNAIL_PG_URL" < examples/known-fixes/public-long-in-any/manifest.json
rm -rf ./.snail-work/public-long-in-any
)
```

Expected winner: `kf:in-any` or the identical hand-written rewrite (measured, not guaranteed). `= ANY($1)` can avoid expanding a long ID array through `unnest`; the surrounding filter remains unchanged. The `looks-equivalent` candidate removes an ID and must be rejected by result equality.

The `in-any` known-fix should apply because the original has one non-negated `IN (SELECT unnest($1))` with an unwrapped nonnullable array parameter. The rewrite must pass the full typed result checks before selection. PostgreSQL may already optimize either form, and quick timings are exploratory; a lost timing race is noise, not a correctness failure. This example is separate from the upstream small numeric-list/records examples in table and data shape.
