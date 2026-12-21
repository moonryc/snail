# Public examples

Self-written, redistributable examples only: never copy private application code.
Use one folder per example under `known-fixes/<example-id>/`, containing:

* `manifest.json`: complete runnable manifest (original plus optional candidates).
* `README.md`: setup/run commands, expected winner, why it can improve, limitations.
* Optional `skip.json`: a complete counterexample that must not trigger that rule.
* Optional `fixture.sql`: a small, public, disposable PostgreSQL fixture.

Folder IDs are example IDs, not a fixed registry: follow-on PRs may add several
examples for one rule without overwriting these. Compare the `known_fixes` rule
entries and the ordinary candidate measurements; an applied rule is no promise
of a win. Timing selection is always measured on your machine.

The examples include `await-loop`, `batch-mock`, `offset-keyset`, `in-any`, and
[keyset row comparison](known-fixes/keyset-row-compare/README.md).

Run these commands from the repository root.
Run Node examples on macOS with official Node 24+ (sandbox required):

```sh
cargo build --locked --offline
./target/debug/snail --workdir ./.snail-work/await --mode quick \
  < examples/known-fixes/await-loop/manifest.json
```

For SQL use **your own throwaway** PostgreSQL 18 database. Example setup (local
credentials are fixture-only; stop the container afterward):

Port 55440 must be free; for parallel runs use another host port and the matching URL.

```sh
(
CONTAINER_NAME="snail-example-$$"
docker inspect "$CONTAINER_NAME" >/dev/null 2>&1 && { echo "$CONTAINER_NAME already exists; pick another name/port" >&2; exit 1; }
docker run --rm -d --name "$CONTAINER_NAME" -p 127.0.0.1:55440:5432 \
  -e POSTGRES_PASSWORD=snail_fixture_only postgres:18-bookworm || exit 1
trap 'docker stop "$CONTAINER_NAME" >/dev/null 2>&1' EXIT
for attempt in $(seq 1 60); do
  if docker exec "$CONTAINER_NAME" pg_isready -h 127.0.0.1 -p 5432 >/dev/null 2>&1; then break; fi
  if [ "$attempt" -eq 60 ]; then echo "PostgreSQL did not become ready after 60 attempts" >&2; exit 1; fi
  sleep 1
done
export SNAIL_PG_URL=postgres://postgres:snail_fixture_only@127.0.0.1:55440/postgres
./target/debug/snail --workdir ./.snail-work/examples --pg-url "$SNAIL_PG_URL" \
  pg-template --template snail_tpl_known_fixes \
  --from examples/known-fixes/offset-keyset/fixture.sql
docker exec "$CONTAINER_NAME" psql -U postgres -d snail_tpl_known_fixes \
  -c 'VACUUM ANALYZE records'
./target/debug/snail --workdir ./.snail-work/examples --mode quick \
  --pg-url "$SNAIL_PG_URL" < examples/known-fixes/offset-keyset/manifest.json
rm -rf ./.snail-work/examples
)
```

Wait for PostgreSQL readiness before importing: wait with `pg_isready -h 127.0.0.1 -p <port>` over TCP, because the Unix socket answers during the image's temporary init server (for example `docker exec "$CONTAINER_NAME" pg_isready -h 127.0.0.1 -p 5432 -U postgres`); do not use an application DB or
an existing shared container. `VACUUM` establishes visibility-map coverage for
the index-only boundary subquery; the query runner itself does not mutate a
shared template to make a benchmark faster. SQL CI executes these cases in its
dedicated PostgreSQL service. Quick timings are exploratory; use the default
precise mode for reporting intervals.
