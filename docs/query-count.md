# Query-count selection for repository tests

`kind: "query_count"` runs **your own trusted test** against the original and
supplied function replacements. It finds N+1 / too-many-query opportunities in
ORM code (including code using TypeORM) without mocking the ORM. Test success is
the correctness oracle. It does not prove equivalence beyond that test, measure
SQL latency, infer replacements, or run hostile code safely.

## Setup and manifest

Use an explicitly provisioned **disposable local PostgreSQL 14+ server**.
**Never use a shared, development or application server**, even with a fixture
template: tracked ORM configuration can ignore an environment URL. Start it with the exact PostgreSQL option:

```sh
docker run --rm -d --name snail-count-test -p 55432:5432 \
  -e POSTGRES_PASSWORD=snail_fixture_only postgres:18-bookworm \
  -c shared_preload_libraries=pg_stat_statements
```

On this **new disposable container only**, explicitly restrict system-database
CONNECT grants as administrator:

```sh
docker exec snail-count-test psql -U postgres -d postgres -v ON_ERROR_STOP=1 \
  -c 'REVOKE CONNECT ON DATABASE postgres, template0, template1 FROM PUBLIC'
```

Import a trusted fixture using `pg-template`, or explicitly adopt a fixture with
`pg-template --adopt` ([template lifecycle](sql.md)). `snail doctor --pg-url URL`
checks the preload read-only. A reachable server without it returns **exit 6**,
as does query-count evaluation, with
`-c shared_preload_libraries=pg_stat_statements` in the diagnostic. Ordinary SQL
selection does not require the extension. No extension is installed by doctor.

After importing the fixture, explicitly `REVOKE CONNECT ON DATABASE
snail_tpl_example FROM PUBLIC` as administrator. Do this only for fixture
names on this new disposable server. Do not change shared-server grants to
make a run pass. The evaluator refuses unless every non-system database is a
marked snail template or exact-name scratch clone owned by the tool role:
**exit 6**, `not a disposable server: N other databases`. It checks before the
run and before each independent clone/variant.

Each test receives a fresh random LOGIN role/password, never the administrative
URL. The role has no superuser, CREATEDB, CREATEROLE, replication or BYPASSRLS
rights and cannot SET `pg_stat_statements.track`. Only the clone gets its CONNECT
and schema/table/sequence grants. A catalog check must prove it has CONNECT on
**no other database**, including system/template databases; otherwise exit 6.
The evaluator never revokes another database's PUBLIC grants automatically.
This requires CREATEROLE in addition to the existing template/statistics rights.
Roles are dropped after clone cleanup on success, errors and signals; marked,
old, inactive leftovers are swept after stale-clone cleanup. Existing objects
get data privileges, not ownership: migrations requiring ownership of inherited
objects must use a fixture/test layout compatible with the restricted role.

```json
{
  "version": 1,
  "kind": "query_count",
  "repo": "./fixture-repo",
  "test_command": ["node", "test.cjs"],
  "db_url_env": "DATABASE_URL",
  "code_file": {"path": "src/load.cjs", "start_line": 1, "end_line": 8},
  "candidates": [{
    "id": "batch",
    "code": "async function load(client) { const parents = (await client.query('SELECT id FROM parents ORDER BY id')).rows; return (await client.query('SELECT id, parent_id FROM children WHERE parent_id = ANY($1) ORDER BY id', [parents.map(p => p.id)])).rows; }"
  }],
  "postgres": {"template": "snail_tpl_example"},
  "timeout_s": 120,
  "min_relative_gain": 0.20
}
```

```sh
snail --workdir ./count-run --pg-url "$PG_URL" --manifest count.json
```

This is a separate strict manifest shape ([schema](query-count.schema.json));
`language`, `original`, generated `inputs`, packages, known fixes and timing
thresholds are not accepted. Every listed field except `timeout_s`,
`min_relative_gain` and `link_readonly` is required. Unknown fields are rejected throughout.
`db_url_env` is the *name* read by the test, not a secret or existing URL: the
parent's variable need not exist. It must be an environment identifier, not
PATH, HOME, TMPDIR, TZ or LANG. A missing/invalid name is exit 4 with
`db_url_env missing`.

`repo` resolves relative to the manifest directory (cwd for stdin); `--repo`
overrides it. `code_file.path` is always repo-relative, without traversal. The
existing 1-based inclusive range rules and **whole-file lexer** apply: a single
complete function declaration/binding (including exports), or exactly one class
method including static/async/get/set forms. Partial functions, decorators,
comment/string/template ranges and adjacent declarations/methods are refused.
Candidates are inner declarations, without an export or class wrapper. Copied
replacements keep the original export or class-member context. Method
replacements keep the method name and async modifier; method-form candidate code
is also accepted. Methods/candidates using `this` or `super` are refused; valid
TS access/override modifiers are retained. Before opening a database, Snail
checks the exact splice: the range must occupy the same top-level declaration
kind or class method, without absorbing any neighboring statement or member.
An unprovable boundary is exit 3. See [source-range shapes](manifest.md#read-only-source-ranges). Tests load the replaced file normally,
so their normal Node/TypeScript loader/compiler decides executable syntax.
There are at most 16 candidates, each at most 256 KiB. IDs are unique/nonblank;
`original` is reserved. The original code comes from the selected range.
`timeout_s` defaults to 120, must be 1..600. `min_relative_gain` defaults to 0.20,
may be configured in 0.10..1.0. Invalid values are exit 3.

## Copies, trusted test execution and limits

Each variant is run **twice**, each time with an independent
`<workdir>/repo-copy-<id>` and a fresh template clone. The target repository is
never a test cwd and no replacement is copied back. Workdir/repo overlap is
refused before creating the workdir. The repo must be a Git working tree:
tracked and nonignored untracked files are obtained with `git ls-files`;
`.git` is excluded. Ignored secrets such as `.env` are not copied. Installed `node_modules` directories are an explicit exception to ignores:
they are **linked, not copied**, without reading or hashing file contents.
Link metadata is inspected to reject workspace dependency symlinks that resolve
back into repository source outside `node_modules`; the error names the package.
Inspection follows no directory symlinks and is bounded at 1,000,000 entries.
Optional `"link_readonly":["vendor","packages/shared-deps"]` adds other
repo-relative dependency directories. These directories must exist inside the
canonical repo, without traversal or `.git`. Linked roots must not overlap.
A linked directory is refused if it contains the `code_file` or lies anywhere
within the code file's containing directory tree. In particular, a root-level
measured file cannot coexist with dependency links; put source in a separate
`src/` directory. These checks include canonical targets, not only path spelling.

Provision dependencies yourself first; snail never installs them or runs install
scripts. The 100,000-file / 512 MiB copy and source-fingerprint limits apply to
**copied source files**, not linked dependencies. Directory discovery is bounded
at 100,000 entries with a bounded number of roots; explicit directories are not walked.
Nondependency symlinks, special files, missing tracked files and non-UTF-8 paths
are still refused. In-tree dependency layouts may contain their own package
links; those remain part of the caller-trusted installation. Source fingerprints
cover copied files and linked-root destination paths, not dependency content changes.

**Trust limit:** the test can read these directories and resolve their installed
packages. They are your trusted repository dependencies, not sanitized snapshots.
On macOS the existing trusted-test policy permits reads and denies writes to the
linked targets; writable working data belongs in the copy. Read-only dependency
links are refused on other platforms with exit 6 and
`read-only dependency links need macOS`, before database setup or test execution.
Link-free query-count runs on other platforms still have source-change detection
only, not OS write isolation. Do not treat this mode as a way to run hostile code. The same dependency-link
rules apply to the temporary repository tooling copy used by TS/JS `code_file`
runs; the untrusted candidate/package allowlist is unchanged.

The copies, bounded stdout/stderr files and profiles remain in the workdir for
inspection. Treat the entire workdir as sensitive and remove it yourself.

The test runs **outside the untrusted-candidate sandbox**. `test_command` is an
argv array, not a shell string. Use `node`, a test-runner executable, or `npm test`
as separate arguments; no shell interpolation is done. The inherited environment
is cleared completely. The only inherited value is **PATH**; LANG=`C.UTF-8`,
TZ=`UTC`, and fresh HOME/TMPDIR directories inside the copy are set explicitly,
plus `db_url_env` containing a freshly constructed clone-role URL and a fresh
`SNAIL_QUERY_COUNT_RUN_TOKEN` marker inherited by test subprocesses. That marker
name is reserved and cannot be selected as `db_url_env`. In particular these
are removed (unless the name is exactly the selected `db_url_env`):

- PGHOST, PGDATABASE, PGUSER, PGPASSWORD, PGPORT, PGSERVICE;
- DATABASE_URL and other DATABASE_URL-like / DB URL variables;
- all other credentials, NODE_OPTIONS, loader options and environment settings.

Tests must explicitly use the selected URL and close their connections; leftover
clone sessions refuse the count as incomplete. Snail
refuses **any URL** (`a URL in the command`) or numeric `host:port`-like command
argument (`a host:port in the command is not the clone`), exit 4. This conservative
check may reject a harmless colon-number argument. The clone does not exist when
arguments are validated; no hardcoded endpoint is accepted. This is not static
analysis of test source or a general connection interceptor.

On macOS, Seatbelt allows subprocesses/system-tool reads but **writes only inside
the copy** (plus `/dev/null`) and outbound TCP only to **localhost at the clone's
port**. A profile startup check must pass or execution is refused (exit 6).
This is a trusted-test profile, not the candidate VM/Node permission profile.
Seatbelt itself restricts a TCP endpoint, **not a PostgreSQL database name**.
The disposable-server guard and clone-only login add the database identity
boundary. A tracked ORM URL naming another database must not be usable with the
run credentials; hardcoded administrative credentials remain caller-trusted
code and are not a reason to use a shared server.
On Linux, link-free runs have **no OS filesystem/network isolation** for this trusted-test
path. Source bytes, modes, mtimes and file inventory are checked after each run;
a detected change refuses with exit 4:
`the test touches anything outside the workdir copy if detectable`.
This is detection, not rollback, and cannot detect reads, ignored-file changes,
restored changes or unrelated outside writes. Never submit untrusted tests,
loaders, runtime tools, or candidates to this path. Do not modify the repo,
dependencies, Git configuration or workdir concurrently.

The wall timeout kills and waits for the **whole owned process group**, not only
the direct child. The group is also killed after normal exit to stop lingering
children. Signal interruption uses the same cleanup path. Every run has a unique
random environment marker. After normal exit, timeout or interruption, snail uses
`ps` to find this user's processes carrying that exact marker and SIGKILLs them,
including ordinary detached/setsid descendants. Inspection must be available
before execution (else exit 6); cleanup is bounded and refuses if incomplete.
Found PIDs are recorded in `terminated_processes` and in each copy's
`.snail-process-cleanup.json` (including error/signal paths). A nominally passing
test with lingering detached processes is disqualified. Marker cleanup is best
effort, not a containment boundary: malicious code can erase its marker or change
identity. OS scheduling stalls/resource exhaustion cannot be bounded by a
userspace timeout. Combined stdout/stderr over 2 MiB stops the
test; output is never emitted on snail's stdout. Test failure/timeout disqualifies
a variant, rather than becoming a fast result.

## Database statistics and selection

The existing marked-template/idleness checks, unique scratch allocation, scoped
stale cleanup, ordinary non-FORCE DROP, and signal cleanup are reused. Only one
explicit local TCP host (`localhost`, `127.0.0.1`, `::1`) is supported. Multi-host,
Unix-socket, hostaddr and connection-options configurations are refused. The URL
must specify a user; credentials are encoded into the fresh URL, never reported.

On each clone snail creates `pg_stat_statements` if needed. Its monitoring
session alone sets `pg_stat_statements.track=none` so **none of snail's setup,
reset or observation statements enter the result**. Test sessions retain normal
server tracking; `track=none` as the server default is refused. The role must be
able to install the extension (or inherit it from a provisioned template), set
this monitoring parameter, read statistics, and execute scoped reset. On a
non-superuser setup, provision the extension and grants explicitly with trusted
administration. Do not grant these capabilities on a production server. The
throwaway fixture account is not a deployment-role recommendation.

After all setup, snail resolves the clone's database OID and the fresh test-role
OID, then calls `pg_stat_statements_reset(run_role_oid, 0::oid, 0::bigint)`. This
role-scoped signature is mandatory: unavailable/denied signatures refuse with
exit 4, **never a global reset**. Unique role IDs isolate concurrent invocations;
variants within an invocation run serially. Clone creation plus immediate
`REVOKE CONNECT FROM PUBLIC`, and the run-role CONNECT audit, take the same fixed
session advisory lock in `postgres` (including when the supplied URL names a
different maintenance database). This prevents concurrent invocations from
observing another run's not-yet-restricted clone. Lock acquisition is bounded
at 10 seconds; the administrative account needs CONNECT on `postgres`. The lock
is released before running any test. A missing clone OID still refuses
with exit 4: `the clone's dbid can't be determined`. Keep the dedicated server's
statistics configuration stable.

Counts include everything the test role sends: setup, transactions, queries and
cleanup. PostgreSQL reports successful completed statements, not failed or
never-completed statements or wire round trips. With server tracking `all`,
nested routine statements also count. This is a `pg_stat_statements` workload
metric, not a protocol-level counter.

Statistics count **all databases** for the fresh test role (`WHERE userid =
run_role_oid`), not only the clone's database ID. Work cannot disappear from the
score merely by changing the database name. The monitor resets only that unique
role's entries, never other users' entries. Before/after snapshots of
`pg_stat_statements_info.stats_reset` and `dealloc` must be identical; a global
reset or eviction refuses with **`query count not trustworthy`**.

Role creation sends only a client-generated SCRAM-SHA-256 verifier (using the
PostgreSQL protocol library), never the plaintext password in SQL. When permitted,
`SET LOCAL pg_stat_statements.track_utility=off` also excludes that administrative
statement. Creation and cleanup marking commit atomically, so an interrupted
creation cannot leave an unmarked committed role. The plaintext credential is
only used for the fresh clone-role connection URL, never the report.

The test role must have no `pg_monitor`/`pg_read_all_stats` or monitor-role
membership, no parameter SET rights for statement tracking, and no EXECUTE on
**any overload** of `pg_stat_statements_reset`. Unsafe fixture grants refuse
before the test runs. No `REASSIGN OWNED` is used: clone-local object grants
cannot transfer shared database/template ownership. Independent database-counter
heuristics are not used: role identity and restricted reset/tracking authority
provide the counting boundary without workload-dependent heuristics.

A variant qualifies only when both tests exit **0** and both **call counts are
identical**; otherwise its reason is `test failed` or
`nondeterministic query count`. Nondeterminism disqualifies that variant (exit 0
with original retained if none qualify), not a randomly chosen measurement.
Baseline failure/nondeterminism/zero calls cannot select a rewrite.

A passing candidate must reduce calls by **at least 20%** (or the configured
threshold, minimum 10%) and return **no more than 110%** of the original's total
rows in **each** corresponding repeat. Fewer rows are allowed: the test must
still certify its expected behavior. There is no lower row floor. Ties use fewer
calls, then manifest order. Wall time is informational only; timing selection,
quick/precise mode, cache and known-fix generation are not used.

## Report and fixture

The atomic workdir-only JSON report has `kind`, `decision.winner`, threshold,
isolation description, `scratch_cleaned`, and `variants` in original/manifest
order. Each variant has `id`, `passed`, `reason`, and exactly two `runs`. Each run
has `passed`, exit code, wall milliseconds, `terminated_processes` and `counts`:

- `calls`, total `rows`, `distinct_statements` (statistics entries);
- `top_statements`: up to five normalized statements ordered by calls, with
  their call/row totals. Statement text may expose table names or other sensitive
  SQL. It is written **only in the workdir**, never the usage journal/stdout.

No DB URL, inherited environment or test output is copied into the JSON report.
Stdout is selected replacement code only (or the exact original range, with the
usual final-LF policy), after successful report/clone cleanup. Retaining the
original is success, **not** a certificate that it passed.

`tests/query-count-fixture` is a self-written Node/`pg@8.16.3` project. CI installs
its pinned lockfile with `npm ci --ignore-scripts`, never during snail execution.
Five parents expose six N+1 calls versus two batched calls, both returning ten
total rows; a broken rewrite fails the real test. Contracts also exercise
manifest-order ties, excess rows, repeat-dependent counts, env scrubbing,
.gitignore, original hashes/metadata, timeout cleanup and missing preload.
The PostgreSQL CI job starts its own container with the preload flag and retains
a second non-preloaded disposable server for missing-extension/adoption checks.
