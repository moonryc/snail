# PostgreSQL candidates (step 3)

SQL runs on Linux or macOS; it does not need Node or Seatbelt. Supply an existing,
**caller-controlled, trusted** PostgreSQL server. snail never starts/stops a
server, installs anything, connects to a discovery service, terminates sessions,
or reads an application's database. Its network client connects only to the
server(s) explicitly named in `--pg-url`.

## Template provisioning and lifecycle

Run these commands from the repository root.

Use a **dedicated LOGIN CREATEDB role without superuser** for both import and
execution, owning only its tool-only templates/clones. For example, an
administrator can provision `CREATE ROLE snail LOGIN CREATEDB NOSUPERUSER
NOCREATEROLE NOREPLICATION NOBYPASSRLS;` and set its login secret separately.
Do not benchmark as postgres/superuser: privilege restrictions are defense in
depth in addition to the query allowlist. The disposable test fixture's postgres
account is not a production role recommendation.
Do not give it access to unrelated application databases. PostgreSQL database
cloning needs an administrative connection to a maintenance database (usually
`postgres`), not to the template. The current synchronous client uses `NoTls`:
only explicit localhost/127.0.0.1/::1 addresses or a Unix socket are accepted by
default (every multi-host/hostaddr entry is checked). Use a local disposable
server or an explicitly established encrypted tunnel. Non-local hosts are
refused **before connecting** unless `--pg-allow-remote-plaintext` is supplied.
That flag knowingly permits unencrypted login credentials, parameters and rows
on the network; it does not enable TLS. URLs requiring TLS fail closed; native
TLS support is deferred. URLs/passwords are
not included in reports or connection errors. Command-line arguments may still
be visible to other local processes; protect your host and credentials.

Port 55440 must be free; for parallel runs use another host port and the matching URL.

```sh
(
# Only if YOU want a local throwaway test server (not done by snail):
CONTAINER_NAME="snail-example-$$"
docker inspect "$CONTAINER_NAME" >/dev/null 2>&1 && { echo "$CONTAINER_NAME already exists; pick another name/port" >&2; exit 1; }
docker run --rm -d --name "$CONTAINER_NAME" -p 127.0.0.1:55440:5432 \
  -e POSTGRES_PASSWORD=snail_fixture_only postgres:18-bookworm \
  -c shared_preload_libraries=pg_stat_statements || exit 1
trap 'docker stop "$CONTAINER_NAME" >/dev/null 2>&1' EXIT
for attempt in $(seq 1 60); do
  if docker exec "$CONTAINER_NAME" pg_isready -h 127.0.0.1 -p 5432 >/dev/null 2>&1; then break; fi
  if [ "$attempt" -eq 60 ]; then echo "PostgreSQL did not become ready after 60 attempts" >&2; exit 1; fi
  sleep 1
done
export PG_URL=postgres://postgres:snail_fixture_only@127.0.0.1:55440/postgres

# Explicit, once per data revision. Only trusted, transaction-compatible plain
# SQL is accepted: CREATE TABLE / INSERT / COPY-less SQL data scripts, optional
# DROP TABLE IF EXISTS for refresh. Not psql \commands or pg_restore archives.
snail --workdir ./.snail-work/run --pg-url "$PG_URL" pg-template \
  --template snail_tpl_known_fixes --from examples/known-fixes/offset-keyset/fixture.sql

snail --workdir ./.snail-work/run --report report.json --mode quick \
  --pg-url "$PG_URL" < examples/known-fixes/offset-keyset/manifest.json
# stdout: SQL only; report: ./.snail-work/run/report.json

)
```

The import subcommand creates only `snail_tpl_<name>` (lowercase ASCII letters,
digits and underscores, maximum 63 bytes), and marks it with database comment
`snail tool-only template v1`. It refuses to overwrite an unmarked database.
An explicit refresh applies the supplied script in a transaction on the marked
template; include your schema/data replacement SQL. Failed refresh rolls back,
leaving the previous template intact. A failed initial import drops its new DB.
The dump is **trusted schema/data input**, not an untrusted candidate. An AST
allowlist permits only public CREATE TABLE/INDEX, INSERT, SELECT and DROP
TABLE/INDEX with the safe expression subset (plus generate_series for fixtures).
Database/role/server management, transaction/session control, external I/O and
arbitrary functions are refused before connecting. Defaults/DDL remain trusted
input; supply transaction-compatible replacement schema/data, not application
migrations. This is not a general pg_dump/psql restore frontend.

Before import/refresh and before every run, snail checks `pg_stat_activity` for
connections to the template. If any exist, it refuses and asks you to close them.
It never calls `pg_terminate_backend`, DROP ... FORCE, or disconnects other users.
PostgreSQL's own CREATE DATABASE check closes the inspection/clone race safely.

Every evaluation creates a unique `snail_run_<pid>_<nanoseconds>` database
using `CREATE DATABASE ... TEMPLATE`, connects only to that clone, validates
relations, then ANALYZEs it before preparing/evaluating candidates. Normal
completion, prepare/validation failure, SQL timeout and report-independent error
paths close the owned connection and DROP the clone. SIGINT/SIGTERM are handled:
a signal-safe notification wakes an ordinary thread, which cancels only the
owned query (never terminates a session); normal unwinding rolls back, closes
the owned connection and drops its clone, then exits 130/143 without winner code.
Maintenance cleanup is never a cancellation target. Scratch `DROP DATABASE`
forces a PostgreSQL checkpoint, so its separate statement timeout is 30 seconds;
its lock timeout remains 500 ms and it never uses `FORCE` or terminates sessions.
The existing destructor retry remains. Query statement limits are unchanged.
Explicit cleanup failure returns exit 6 instead. `--pg-progress` optionally emits the owned scratch
creation/readiness event on stderr for lifecycle monitoring; stdout stays code.

At SQL startup (evaluation or template refresh), stale cleanup considers only
current-role-owned `snail_run_<decimal-pid>_<decimal-nanoseconds>` names,
with an encoded creation timestamp more than one hour old and **no connections**.
The `snail_run_` namespace is reserved for tool clones. PostgreSQL DROP without
FORCE rechecks connections, so a connection/lock race preserves the database.
Malformed names, other prefixes, other owners, active and recent clones are
untouched. SIGKILL, crashes, network loss/server failure or lost DROP permission
can still leave a clone; inspect it manually or let the bounded-scope startup
sweep remove it after an hour. There is no broad janitor or forced disconnect.

## Manifest

SQL requires `postgres` and a `--pg-url`. `original.entry` must be omitted/null.
`inputs.cases` is still required; it supplies explicit typed positional values.
`inputs.seed` works as for TS/JS. SQL uses its own scales/types, not
`inputs.generated_sizes`, `inputs.types`, `repo` tooling or mocks.

```json
{
  "version": 1,
  "language": "sql",
  "original": {"code": "SELECT id FROM orders WHERE id > $1 ORDER BY id LIMIT 10"},
  "candidates": [],
  "inputs": {"cases": [{"args": [0]}, {"args": [50]}], "seed": 42},
  "postgres": {
    "template": "snail_tpl_orders",
    "writing": false,
    "parameters": [{"type": "int"}],
    "scales": [
      {"size": 100, "args": [100], "jitter": [10]},
      {"size": 1000, "args": [1000], "jitter": [10]},
      {"size": 90000, "args": [90000], "jitter": [10]}
    ],
    "statement_timeout_ms": 500
  }
}
```

Exactly three scales, strictly increasing positive `size` labels. You define
what grows: offset, tenant size, date-range endpoint, LIMIT, etc. The template's
physical data is fixed for the entire run; snail never silently resizes it.
`args` gives one base value per parameter for that scale, and `jitter` gives one
nonnegative integer per parameter (at most 1,000,000). Every batch/call mixes the
seed, batch, call and argument positions independently. Numeric jitter adds a
seeded integer in `[0,jitter]` to an **integer** base; text jitter appends a seeded
`_<integer>` suffix; timestamptz/date jitter adds seconds to an RFC3339 base.
Array/boolean parameters use jitter 0. At least one parameter per nonempty scale
must have positive, valid jitter. Zero-parameter queries are allowed but of
course cannot receive fresh parameters. Small domains may repeat generated
values; generation is not a proof of uniqueness or exhaustive coverage.

The shared scalar/array description grammar is extended for SQL, under
`postgres.parameters` (strict objects; depth at most five; `max_parameters` defaults to 16, hard maximum 64):

```text
{"type":"int"} | {"type":"bigint"} | {"type":"numeric"}
| {"type":"text"} | {"type":"timestamptz"}
| {"type":"number"} | {"type":"string"} | {"type":"boolean"} | {"type":"date"}
| {"type":"array","items": <scalar-or-nullable-scalar>}
| {"type":"nullable","items": <description>}
```

Aliases: number = float8, string = text, date = timestamptz. `int` is signed
32-bit; bigint signed 64-bit (use decimal JSON strings beyond exact JSON-number
precision). Numeric accepts finite numbers or decimal strings of at most 256
bytes; **strings preserve decimal precision**. Text is exact UTF-8, no NUL,
maximum 64 KiB. Timestamps are typed PostgreSQL strings; generated cases include
leap day and both UTC instants of US DST fall overlap, plus the spring gap edges.
Nullable wraps any supported type and generates SQL NULL. Arrays are one-level,
at most 4096 elements; nullable elements differ from the text `"NULL"`.

Values are bound, never interpolated: one prepared statement per variant,
explicit PostgreSQL parameter type OIDs, text-format parameter encoding, binary
result decoding. PostgreSQL performs final type/value validation. Explicit cases
plus 12 independently indexed typed edge cases plus all three scales run before
sampling and again afterward. Edges deliberately include negative/boundary ints,
fractions, Unicode and NULL. Queries with a narrower domain must safely clamp or
handle those inputs (e.g. clamp an OFFSET); baseline errors fail closed, not an
assumption that an error is a valid expected result.

## Safety contract and intentionally narrow SQL subset

Every invocation (including original, warmup, oracle and EXPLAIN) runs inside a
transaction, always explicitly ROLLED BACK. A dropped connection is a backstop.
Default is `SET TRANSACTION READ ONLY`. `postgres.writing: true` explicitly
marks every variant in the comparison as writing and admits INSERT/UPDATE/DELETE,
still rolled back. INSERT accepts VALUES or SELECT, optionally RETURNING; MERGE,
ON CONFLICT and DEFAULT expressions remain refused. Referenced writing-mode
tables must have no column defaults or identity columns: omitted values must not
invoke nontransactional sequences or hidden expressions. Writing equality
also snapshots and compares the final contents of every referenced table after
each invocation, outside its timer; matching RETURNING rows alone is not enough.

Each transaction sets statement_timeout (default 500 ms, configurable 1–2000),
lock_timeout 100 ms and idle_in_transaction_session_timeout 2000 ms. Statements
are also bounded by the remaining evaluation budget. Setup/ANALYZE has a separate
2-second statement limit. Search path is `pg_catalog,public`, standard_conforming_strings is forced on
before PostgreSQL prepares statements, for parser/execution alignment, timezone UTC and
work_mem 16 MiB. Prepared execution is serial, not concurrent across variants.

`sqlparser`'s PostgreSQL AST must contain exactly one statement (one optional
trailing semicolon and comments are fine). SQL is executed as supplied, not
rewritten or reprinted by the parser. A fail-closed AST allowlist admits SELECT,
VALUES, subqueries, ordinary joins/set operations, basic expressions/casts and
these built-ins: count/sum/avg/min/max/coalesce/nullif/lower/upper/length/abs/round/
array_agg/cardinality/unnest/greatest/least. The supported trim forms are:

- `btrim(value [, characters])`, `ltrim(value [, characters])`, and
  `rtrim(value [, characters])`.
- `trim([direction] value)`, `trim([direction] FROM value)`, and
  `trim([direction] characters FROM value)`, where `direction` is `LEADING`,
  `TRAILING`, or `BOTH`.

Comma-separated `trim` forms such as `trim(value, characters)` and
`trim(FROM value, characters)` are refused; use the `FROM` syntax or a named
function above. All operands remain subject to the allowlist. For the `FROM`
form with omitted characters, the parser supplies a default space internally;
PostgreSQL still prepares and executes the original SQL. Allowlist refusals name
the function, operator, or type where possible, without printing function
arguments or type modifiers.
No arbitrary routines or operators.
Only unquoted lowercase public ordinary tables are supported. Refuse DDL,
SELECT INTO, COPY (including PROGRAM), ALTER SYSTEM, session/transaction control,
multiple statements, file/server/network functions, dblink, catalog/other-schema/
other-database relations, arbitrary table functions, locking SELECT, recursive
CTEs and unknown AST expression forms. Ordinary WITH supports multiple/nested
CTEs with PostgreSQL visibility (only preceding siblings inside a definition).
CTE aliases are not mistaken for physical tables; qualified public names still
refer to physical tables. Data-modifying CTEs require `writing: true`. Rejection is **exit 4 before any database is cloned**.

The template is trusted data, not an executable application schema. User or
extension routines, custom types/operators, views, foreign/partitioned tables,
inheritance (including child tables), RLS, rules, user triggers and generated/
custom-type columns are refused. Inheritance would hide uninspected descendant
relations/constraints, even when the parsed parent looks safe.
Writing queries additionally refuse all triggers, FKs/check constraints and
partial/expression indexes. These conservative refusals prevent hidden work or
side effects that the candidate AST cannot describe. Do not install hostile
objects in pg_catalog or modify the template concurrently. This is not a SQL
sandbox against a malicious PostgreSQL administrator, nor CPU/RSS/storage
containment; use a disposable server for adversarial workloads.

Every referenced physical table must be nonempty, except explicit mutation
targets (so an INSERT can populate an empty table); otherwise exit 4 explains
which table is empty. A parameter producing zero matching result rows is fine.
At most 16 distinct tables may be referenced across all variants.
Each query/state result is capped at 200,000 rows and 32 MiB (not a server memory
limit). Resource failures never qualify a candidate.

## Equality, timing and reports

The original and every surviving candidate get the same primary preflight,
calibration (if needed), fresh timing inputs (unless served from cache), and
post-checks. The untimed repeatability replay, timing oracle, and any mismatch
rerun use separate prepared statements. This keeps those executions out of the
measured original's custom/generic plan history. They still share a scratch
connection and database caches. Every execution uses the ordinary transaction
guards and rollback. A candidate with byte-identical SQL and the same parameter
binding is checked and timed normally but cannot win; the report explains why
in `not_selected_reason`.

Before timing, each array parameter also gets independent correctness-only
lengths **5, 9, 17, 64, 4093 and 4096**, with non-zero values beyond short prefixes
and NULL suffixes when the item type is nullable. Nullable arrays are forced
present for these checks. These cases never enlarge timed arrays: timing still
uses the manifest's bounded base shapes and fresh batches. The postcheck repeats
the boundary suite. A first-four-elements aggregate rewrite must fail, not win.

Result column names, PostgreSQL type OIDs and type modifiers (including numeric
precision/scale and varchar length) must match exactly, positionally.
NULL is distinct from any non-NULL value. Binary cell values compare exactly:
integers/text/booleans/arrays/timestamps are exact; timestamps compare UTC
instants. Floats use exact wire bits (signed zero differs; no epsilon); numeric
uses exact PostgreSQL binary representation, including scale. This deliberately
rejects some mathematically equivalent numeric rewrites rather than hiding a
wrong result. 

Rows are compared as **multisets**, retaining duplicate counts, unless the
**original's outer Query AST** has ORDER BY. Outer wrapping parentheses are
unwrapped; ORDER BY inside a FROM/scalar subquery, window or literal/comment does
not count. If every sort key can be identified in the output, rows are compared
as **ordered peer groups**: exact group sequence, multiset (including duplicate
counts) within a contiguous group of equal sort keys. Simple output names,
ordinals and exact projected expressions/qualified columns are recognized;
ambiguous/wildcard projections fail closed. NULL keys are peers. Built-in scalar
sort semantics (including numeric scale, float zero/NaN, bpchar spaces and
interval equivalence) and arrays of these scalars are used only to find peers;
returned cells still compare as exact original wire values. Exotic key types
whose sort equivalence cannot be reconstructed conservatively remain exact.
If a key is hidden, ambiguous or unsupported, keep exact row order and report
`order_note: "order not total: peers compared exactly"`. Candidate ORDER BY does
not change the original's rule. LIMIT still compares the observed row multiset,
not every possible legal tie-boundary subset.
Canonical binary rows are sorted (globally when unordered, within peers when
applicable), length/tag encoded and SHA-256 digested **outside each call's timer**.
Every timed call, including the
original and calibration, is compared with an independently run original oracle
for the same fresh parameters. The same parameters go to all variants in a round.

Calibration targets 2 ms quick / 20 ms precise measured time per sample, clamped
to 1–64 calls and remaining wall budget for generated inputs. For a workload,
calibration covers the whole case set, and each sample runs complete cycles so
every case has equal weight. The precise runtime estimate uses measured wall
costs of whole checked batches, not the cost of an individual input multiplied
by the batch length. It includes the oracle and only the surviving statements
that actually need fresh samples. This estimate is informational: setup and
one checked lap already have to fit within the 60-second evaluation budget, so
the minimum eight-round projection cannot exceed the 600-second refusal
threshold. The actual wall budget governs PostgreSQL sampling.

The client timer includes query dispatch, execution, network transfer, and row
decoding/collection; it excludes BEGIN/SET/ROLLBACK, input generation, state
snapshots, sorting/digest, and comparison. Round order rotates A/B/C, B/C/A,
C/A/B. Quick uses three exploratory rounds and an eight-second evaluation budget
plus two seconds reserved for report/cleanup; precise uses adaptive 8–128 rounds
(until a bound decision, precision target, or cap) and 60 seconds. The reserve
for post-checks follows the surviving statements; there is also a reserve for
EXPLAIN. Only complete rounds are kept on sampling exhaustion. Fewer than three
samples at any scale cannot win. A slow/unreachable server, connection/cleanup,
and OS scheduling mean these are not hard real-time process limits (TCP connect
timeout is one second per address).

Cached timing summaries only nominate finalists. Each finalist gets a newly
prepared original/candidate pair with the same preflight cases, two discarded
alternating warm-up batches per scale, and fresh alternating confirmation
samples at every scale against the untimed oracle. The largest-size gain and
smaller-size regression guards are rechecked with those fresh samples. Both new statements must pass a final check before the
confirmation can authorize a winner; the primary post-checks still run.

A timed output mismatch fails the candidate immediately. An optional diagnostic
rerun uses fresh statements after timing, post-checks and EXPLAIN, under a
separate 100 ms allowance. This allowance is best-effort, not a hard wall-clock
deadline: cancellation and cleanup can take longer. Workload runs omit these
reruns to preserve the shared budget for all input sets. The diagnostic cannot
change selection; if it is skipped or does not finish, the original mismatch
remains the basis for rejection.

Median and the same order-statistic median interval used by adaptive stopping
are reported: quick three-sample min/max has 75% fixed-n IID coverage; precise
requires at least 8 fresh deciding samples and reports their actual fixed-n
order-statistic coverage (at least 95%, e.g. 99.21875% at 8 samples).
These are **not significance or adaptive coverage guarantees**. The shared
selector requires >=10% AND >=1 µs gain
from candidate upper bound to baseline lower bound, plus median floors.
A smaller size fails only if BOTH >5% AND >the absolute floor slower. Every loser has `not_selected_reason`. An original failure/incomplete
sampling retains the original, explicitly unverified, with exit 0.

`report.postgres` records timeouts, seed, ordering/writing policy, calibrated
counts, total wall time and successful cleanup. It includes EXPLAIN (ANALYZE,
BUFFERS) lines for original and selected winner at the largest scale's base
parameters, never stdout. EXPLAIN errors are explicit lines rather than invented
plans. `execution` stays the TS/JS-specific field and is null for SQL.

## Tests and CI

`tests/fixtures/postgres.sql` is a self-written public 100k-order/100-customer
schema, imported once per suite, then cloned per CLI run. `tests/postgres.rs`
covers correlated subquery/JOIN and OFFSET/keyset wins, IN-list vs ANY (the list expands all array entries with SELECT unnest($1)), real typed bigint/numeric/
text/timestamptz/DST/NULL values, inheritance refusal,
duplicates, ordered/unordered rows, result type/type-modifier mismatch, writing/state equality,
SQL refusal, open-template session preservation, session string-setting independence, real timeout cleanup, empty
tables transactional refresh and database-management dump refusal. No real application data or shared DBs.

```sh
SNAIL_TEST_PG_URL="$PG_URL" cargo test --locked --offline --test postgres -- --nocapture
```

Without that variable, real-server tests print a clear SKIP line. The separate
Ubuntu CI job sets it and runs against its own postgres:18 service. macOS CI
keeps the TS/JS/Seatbelt suite. AST/parameter/hash unit tests need no server.

`tests/postgres_review.rs` adds the review's first-four false-win regression,
ordered peer/fallback policies, preconnection remote-plaintext refusal,
event-synchronized SIGINT/SIGTERM cleanup, and stale-sweep scope/active-session
preservation. Lifecycle tests synchronize on `--pg-progress`, not readiness
sleeps/polling. Both SQL integration binaries run in the Ubuntu PostgreSQL job.


## Known-fix SQL proposals

[Known-fix rules](known-fixes.md) conservatively propose boundary-key paging and
IN-to-ANY changes. `keyset-row-compare` additionally turns same-direction
lexicographic OR chains into row comparisons, requiring matching ORDER BY and
actual NOT NULL constraints for every cursor column in the clone schema.
Nullable or mixed-direction shapes are skipped, not inferred safe from data.
A key declaration is verified against the scratch database's
unique NOT NULL index, not trusted on assertion. IN scalar-list packing is an
internal per-candidate binding adapter applied to every argument vector and
EXPLAIN. The report states the array binding required when adopting printed SQL.
All checks, every timed output, row-order/NULL/type/state equality and rollback
requirements are unchanged. Readable failures name paths such as
`$.rows[0].total: expected NULL, actual 0`.

## 1.2 migration cleanup

New databases use `snail_tpl_` (tool-only templates) and `snail_run_` (scratch
clones). Recreate templates with `snail pg-template`, or explicitly adopt an idle,
role-owned existing template as described below; old templates are never adopted
or deleted automatically. For this release only, the stale-clone sweep
also recognizes `codeopt_run_`. Both scratch namespaces require the exact
`<pid>_<epoch-nanoseconds>` suffix, an age strictly greater than one hour,
ownership by the connected role and no open connections. DROP never uses FORCE
and never terminates sessions. Other names, fresh clones and other owners are
untouched. Rename any environment overrides to `SNAIL_*`; old names are not read.

## Deterministic date/time and JSON expressions

The allowlist additionally admits `date_trunc`, `date_part`, `EXTRACT`, two-date
`age`, `make_interval`, `AT TIME ZONE`, and `to_char`/`to_date`/`to_timestamp`
with exactly two arguments and an explicit nonempty **literal** format string.
Temporal/interval, JSON/JSONB and JSONPath built-in casts are supported. Literal
temporal values must use numeric ISO-style dates/times, not clock-relative words.
Setup pins UTC, `DateStyle=ISO,YMD`, and `lc_time=C`; equality remains wire-exact.

`now()`, `current_timestamp`, one-argument `age`, random/sequence/side-effect
functions and timezone-dependent JSONPath `_tz` routines are not admitted.
To pin a clock, pass one fixed RFC3339 value as a `timestamptz` parameter with
jitter 0, and use `$N` instead of `now()` in **all** variants. If parameterized,
keep another workload parameter's jitter positive. This is a caller-pinned value,
not permission to execute `now()` or to access the server clock.

JSON support includes constructors (`json[b]_build_object/array`), aggregates
(`json[b]_agg`, `json[b]_object_agg`), conversion (`to_json[b]`, `array_to_json`,
`row_to_json`), length/type/extract/strip functions, `jsonb_set`/`jsonb_insert`,
`jsonb_path_exists/match/query/query_array/query_first`, and operators `->`, `->>`,
`#>`, `#>>`, `@>`, `<@`, `?`, `?|`, `?&`, `@?`, `@@`, `#-`. JSON array elements,
each/object keys, and `jsonb_path_query` can also be used as table functions.
No arbitrary or schema-qualified routines are enabled. JSON aggregate order is
not normalized: specify ORDER BY inside an aggregate when output order matters.

`postgres.max_parameters` sets a per-manifest positional-parameter ceiling:
default **16**, minimum 1, hard maximum **64**. The parameter list may be empty;
otherwise its length must not exceed that configured ceiling. All explicit args,
scale args and jitter arrays must still match the actual parameter count.
Increasing the ceiling does not change row/byte/time or candidate-count bounds.

## Explicit adoption of existing templates

```sh
snail --workdir ./.snail-work/run --pg-url "$PG_URL" pg-template --adopt archive_fixture
```

`--adopt NAME` is an alternative to `--template NAME --from FILE`, never combined
with either flag. The existing database must be on the **same server selected by
`--pg-url`**, owned exactly by its connected role, and have **zero connections**.
The role also needs CREATEDB, as for ordinary template cloning. The database
must have `datistemplate=false` and `datallowconn=true`; an existing comment is
refused unless it is exactly the tool marker `snail tool-only template v1`.
An already marked eligible fixture may be adopted again without losing data. Adoption does not
connect to or import into the target, create it if missing, inspect another
server, sweep stale clones, drop databases, or terminate sessions. It changes
only that database's tool-only marker comment. Its OID, final name, data, owner,
connection flags/limits and template flag remain unchanged. A safe existing name
may be kept (including a previous template namespace); imported new templates
still require `snail_tpl_`. System/maintenance and scratch names are refused.

To exclude a check/mark race, adoption transactionally renames the **same database
OID** to a unique temporary name and immediately back, taking PostgreSQL's
exclusive database-object lock until commit. The temporary name is never
committed. PostgreSQL itself checks active/prepared sessions while holding that
lock; snail rechecks exact ownership, idleness, template/connection flags,
existing comment and OID before marking. Errors or
interruptions roll back the complete operation, including both renames. New
connections can resume after commit; later evaluations still require idleness.
No other database is altered, even if owned stale clones exist.

Refusals explain the specific condition: missing on the supplied server, not
owned by the connected role (even when running as a superuser), open connections,
lacking CREATEDB, `datistemplate=true`, `datallowconn=false`, an existing foreign
comment, prepared transactions, concurrent busy database operation, or identity
change. Database/runtime refusals return exit 6, invalid names exit 3,
and incompatible flags/maintenance URL usage exit 2. No URL/password is echoed.
Once adopted, use that exact `postgres.template` name in the manifest. Adoption
is an explicit assertion that the existing database is trusted fixture data;
the usual schema and candidate safety checks still run on every scratch clone.

### Undo an adoption

As the database owner, remove only its marker on the same server:

```sh
psql "$PG_URL" -c 'COMMENT ON DATABASE archive_fixture IS NULL;'
```

This does not drop the database, disconnect sessions, or change its data/settings.
It is no longer eligible as `postgres.template` until explicitly adopted again.

Temporal casts unwrap parentheses and accept only complete fixed ISO-style
literals (or infinity), or syntactically known temporal values: temporal typed
literals/casts, supported temporal functions and manifest-typed date/timestamptz
parameters. Text-to-temporal conversions of columns, computed text, text-bound
parameters or subqueries are refused: they can hide clock-relative input.
An actual temporal column can be used directly without casting; the parser does
not guess its catalog type to authorize a cast. Explicit-format `to_date` and
`to_timestamp` remain allowed. Relative/incomplete implicit temporal literals in
age, date truncation/extraction and time-zone operations are refused as well.

Raw relative date keywords (`now`, `today`, `tomorrow`, `yesterday`) are refused
because they read the clock, including implicit coercion by comparisons, CASE
and COALESCE. Matching is case-insensitive and ignores surrounding whitespace.
This includes single-quoted, E-escaped, dollar-quoted and U&-Unicode literals;
the parser decodes escapes before the policy check. For text-only values write
`'today'::text` or `TEXT 'today'` (also with those literal forms), or use a typed
text parameter. Explicit-format `to_date`/`to_timestamp` parse text under their
literal format and remain allowed. `allballs` is not a relative keyword.

Fixed special temporal values `epoch`, `infinity`, `-infinity` and `allballs`
remain allowed (case-insensitive, ignoring surrounding whitespace); they do not
read the clock. PostgreSQL still enforces which temporal target accepts each.

## Counting repository-test queries

[`kind: "query_count"`](query-count.md) reuses template/clone/cleanup operations
but runs a caller-trusted test on a code copy and counts its completed workload
with `pg_stat_statements`. It does not use the SQL-candidate allowlist, rollback
oracle or timing selector. Read its different trust, permission and platform
limits before running ORM/application tests.
