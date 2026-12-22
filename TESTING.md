# snail test gate

This page is the standalone test guide. The complete gate requires macOS and
the official nodejs.org Node 24+ build; PostgreSQL is optional for normal CLI use
but required to exercise the full SQL test suite. No dependencies are downloaded
at runtime. Use `export PATH="$HOME/.cargo/bin:$PATH"` and populated Cargo dependencies.

```sh
cargo fmt --check
cargo clippy --locked --offline --all-targets -- -D warnings
python3 scripts/test.py
cargo build --locked --offline
```

The runner builds once, discovers Cargo test executables and exact test names,
runs explicitly allowlisted isolated correctness-only tests as six parallel
processes, then runs timing-verdict and real-DB groups serially. Unknown new tests
default to serial. Every discovered test must appear in passed/failed/ignored
counts; a missing result, nonzero process or mismatch fails the gate. No retries
or discarded failures. The root crate uses optimization level 2 in dev/test,
with debug assertions and overflow checks explicitly enabled: native timing
contracts must measure a representative verifier rather than unoptimized
canonical-encoding overhead. Dependency profiles remain unchanged.
Per-group logs: `target/test-groups/`. Development:
`python3 scripts/test.py --group cache`. Plain `cargo test --locked --offline`
remains supported and executes the same tests.

Never overlap the full gate with another timing/DB job. Configure an explicit
`SNAIL_TEST_PG_URL` to your own throwaway PostgreSQL container on port 55432,
not any shared development database. Without it, SQL fixtures print a self-skip
message and return; Rust reports those functions as passed, not ignored. Record
that gap explicitly. macOS exercises Node/Seatbelt; Ubuntu CI exercises real SQL.

## Step 5 new test templates

- `tests/cache.rs`: key-dependency table, per-variant hit/miss isolation, real CLI
  precise-to-quick hit, mandatory fresh checks, no-cache/clear-cache, corrupt entry
  rewrite, source sentinel scan, cache symlink containment and bounded LRU. TS
  fixture loop avoids spending most test time measuring tiny VM-call overhead.
  Initial trivial-function fixture: 54.18 s. Revised fixture: 6.79 s; slowest
  single step: first precise run 3.01 s.
- Same file, SQL fingerprint integration: own tool-only template, precise hit,
  refresh data, then miss with full checks. First 100-row fixture: 22.40 s
  (precise step 21.31 s, dominated by transaction overhead). A 100,000-row aggregate
  gives meaningful per-call work: 6.92 s total; precise step 4.25 s. No assertions
  depend on a timing winner.
- Same file, quick-budget acceptance: 16 unchanged async variants force checks
  beyond the shared deadline. External wall must remain <10 s; original retained,
  explicit quick-budget reason and incomplete post-check status. This is
  correctness/latency acceptance, not a speed-selection benchmark.
- `src/known_fixes.rs`: semicolon separators inside expressions must not match.
  Existing unit family, <0.01 s.
- `src/diagnostics.rs`: 20k-character paths produce bounded lines retaining a hash
  of the full path. Existing unit family, <0.01 s.

Timing-sensitive scalar memo rejection now uses precise mode rather than asserting
an exploratory three-sample verdict; all original assertions are retained.
Known-fix contracts assert checks/coverage, not a noisy winner.

Record new test families, timings and slowest steps in this page so the gate
remains reproducible without external process notes.

The three-run acceptance matrix exposed a pre-existing `tests/postgres.rs`
contract mistake: a correct typed-value candidate could legitimately be marked
`winner`, but the test required exactly `passed`. Both correctness-only status
assertions now permit either success status and explicitly require nonzero
checks/timed calls, no failed cases and successful post-checks. The original
failure is retained in the validation artifacts; it is not retried or hidden.

Signal readiness exposed a separate fixture race: PostgreSQL autoanalyze could
connect to a newly populated template between import and clone, correctly
triggering the existing fail-closed "template has open connections" guard.
Reproduced after 22 loops with the owned server's autovacuum naptime shortened to
one second (30 normal-setting loops passed); the failing stderr is now included
in the assertion. Immutable public/test fixture tables disable background
maintenance, including clones. Every scratch evaluation still explicitly runs
ANALYZE, all connection/statement limits and session guards are unchanged, and no
sessions are terminated by snail. Restore server naptime after stress testing.

## Cache winner confirmation regressions

`tests/cache.rs::edited_precise_cache_cannot_crown_a_slower_correct_rewrite`
uses a correct ~20x slower function and edits only the candidate
entry to 0.001 us. It failed before the fix (rewrite incorrectly won; 9.02 s),
then passed with fresh alternating confirmation (5.95 s). It also covers a forged
baseline paired with an uncached candidate. The real SQL cache contract now edits
a distinct candidate entry too (10.74 s total; precise warmup 6.25 s is slowest).
`cached_winner_report_distinguishes_fresh_confirmation` proves a genuinely faster
cached candidate still wins with three exploratory quick samples and at least
eight precise fresh confirmation samples; its provenance
assertion failed before the report-field fix (2.39 s), then passed (1.89 s).
A cache verifier unit test covers missing/expired/incomplete evidence, unchanged
relative/absolute floors, fallback to the next confirmed candidate, and fresh
rather than forged ranking. All timing/DB contracts stay serial in the gate.

The verifier also reproduces an interrupted cached confirmation followed by failed
post-checks: imported numbers are correctly discarded, but the report must still
say cached/unconfirmed, not measured. It failed before the metadata fix (0.01 s)
and passes afterward. The original correctness failure reason remains intact.

Native timing contracts use the production release CLI. The full runner (also
`python3 scripts/test.py --group python`) builds it offline and selects its exact
Cargo JSON executable artifact, never a guessed or stale path. Direct Cargo runs
of `tests/python.rs` need `SNAIL_TEST_TIMING_BINARY` set to that freshly built
release executable. Only the four precise timing contracts use it; all other
contracts retain the optimized dev/test CLI and assertion/overflow guards.
The default-size gating positive requires at least a twofold body win, complete
body/parent samples and both post-checks. A roughly 25% body improvement is a
non-gating diagnostic: overlapping parent intervals must still refuse it.

## 8. New test type log

| Date | Type / file | Wall time | Slowest step | Lesson |
|---|---|---|---|---|
| 2026-12-22 | Combined runtime inventory identity and startup-budget classification, `src/python/isolation.rs`, `src/execution.rs`; related `tests/python_dependencies.rs` | Red missing APIs: 2.98 s, no tests executed; green units 2/2 under 0.01 s each plus 28.50/0.48 s compile; dependency file 4/4 in 23.62 s plus 36.13 s compile | Related dependency target compilation 36.13 s | Require metadata's canonical paths and expected hashes to be present in the inventory; check all bytes freshly once per validation pass, with SDK checks last before loading. Distinguish interpreter startup from correctness-budget exhaustion; keep fixed budgets and guarded profiles. |
| 2026-12-22 | Exact release artifact selection, `tests/test_test_runner.py`, `scripts/test.py`, `tests/python.rs` | Red 24 contracts/four errors 0.31 s; green 24/24 0.33 s | Fixture-free CLI subprocesses and process startup | Select the exact fresh Cargo release binary artifact; reject debug/missing/ambiguous/malformed artifacts. Only native timing contracts use it; other contracts retain guarded opt2 builds. |
| 2026-12-22 | Native phase lifetime, distribution caps and gain diagnostic, `src/execution.rs`, `src/python/native.rs`, `src/report.rs`, `tests/python.rs` | Native/protocol/report contracts 8/8: 7.98 s body plus 5.73 s compile; default-size positive 0/1: 59.437 s external wall | Unoptimized canonical encoding and retained-argument rehash at 100k values | Release results/tracebacks inside the measured snapshot phase before private GC. Use the original phase upper order-statistic bound for every variant, not positive-only paired differences. Expose residual uncertainty without lowering the gain floors or trusting the body clock alone. |
| 2026-12-21 | Additive workload sets, `src/workload.rs`, `tests/workload.rs` | schema + TS/JS 5/5 in 32.21 s; SQL 1/1 in 2.04 s; library 129/129 in 1.34 s | Independent precise TS/JS sets | Require one shared qualifier across generated inputs and all real sets; cover every real case equally in timed batches, preserve fresh inputs and typed SQL binds, and report each set independently. |
| 2026-12-21 | Snapshot-checked unified patch contracts, `src/patch.rs`, `tests/patch.rs` | unit 4/4 in 0.06 s; CLI 4/4 in 8.06 s | Precise positive winner and apply check | Apply the emitted zero-context diff with ordinary Git, verify export/class context and unchanged surrounding lines, and refuse any changed file snapshot, even outside the measured range. |
| 2026-12-21 | Method context in nested template expressions and unresolved original names, `src/source_lex.rs`, `tests/code_file.rs`, `tests/execution.rs`, `tests/fixtures/method-context/` | units 0.39 s; source suite 5.81 s; execution suite 68.81 s; focused unresolved-name checks 1.24 s and 0.94 s | Existing execution timeout contracts | Literal text stays protected; interpolation identifiers, escaped names and Unicode whitespace are inspected. ReferenceError metadata persists across checked sampling calls and worker disposal. |
| 2026-12-21 | Receiver/error-only original admission, workspace-link refusal and platform contracts, `tests/code_file.rs`, `tests/execution.rs`, `src/readonly_links.rs`, `tests/readonly_links_platform.rs`, `tests/packages.rs` | focused error-only check 1.23 s; source suite 5.40 s; execution suite 68.66 s; query-count suite 39.72 s; package suite 32.64 s | Execution timeout contracts and fresh-server test repeats | Error-only return kinds remain explicit even when large diagnostic detail is omitted. Dependency checks inspect symlink metadata, not file contents; non-macOS CLI coverage checks refusal without running a repository test. CI supplies owned PostgreSQL fixtures on macOS so dependency-link tests execute on their supported platform. |
| 2026-12-21 | Contextual source ranges and dependency-copy contracts, `src/code_file/fragment.rs`, `src/readonly_links.rs`, `tests/code_file.rs`, `tests/query_count.rs` | units 0.39 s; source-range suite 4.55 s; real query-count suite 39.79 s; full strict suite 324.693 s (319/319) | Repeated real-server original/candidate runs | Sparse dependency files test the copy cap without allocating a large payload. Validate symlink identity and reads through ordinary tooling; compile normalized export/method forms and verify copied replacement context with the real test oracle. |
| 2026-12-21 | Keyset-row matcher and real SQL admission/selection, `src/known_fixes/keyset.rs`, `tests/known_fixes.rs` | 7 rule units 0.01 s; expanded SQL contract 45.15 s | Existing precise SQL comparison 8.43 s; new precise row win 3.82 s | Require strict prefixes, exact ordering and clone-schema NOT NULL before preparing a row proposal. Observed equality with NULL data cannot replace schema admission. Require all three sizes and >=8 samples for a precise win. |
| 2026-12-20 | Usage-state defaults and overrides, `tests/adoption.rs` | 0.69 s targeted; full-gate adoption group 0.895 s | CLI subprocess startup | Isolate HOME, XDG_STATE_HOME and the journal override per subprocess; verify fallback, off, no-home and tool version without touching the real journal. |
| 2026-12-20 | Migration-prefix lifecycle, `tests/postgres_review.rs`; name bounds, `src/sql.rs` | 3.48 s targeted (both prefixes, sessions and other owners) | Scratch clone creation/drop | Apply exact age/name bounds to both namespaces and keep open sessions alive; test other-owner preservation even with a superuser connection. |

Provision pinned fixtures before the full gate (test setup only):

```sh
npm ci --prefix tests/tools --ignore-scripts --no-audit --no-fund
npm ci --prefix tests/package-fixture --ignore-scripts --no-audit --no-fund
npm ci --prefix tests/query-count-fixture --ignore-scripts --no-audit --no-fund
export SNAIL_TEST_PRETTIER_PACKAGE="$PWD/tests/tools/node_modules/prettier"
# Suppress default journal writes from tests that do not explicitly test logging:
export SNAIL_USAGE_LOG=off
```

Final 1.2.0 local gate: fmt, locked/offline Clippy (`--all-targets -D warnings`)
and build pass. Full `python3 scripts/test.py`: **226 discovered, 226 passed,
0 failed, 0 ignored**, plus 0 doctests; 300.106 s including 13.118 s setup/build.
Real PostgreSQL 18 used a dedicated throwaway container on an automatically
allocated loopback port; it was stopped afterward. Both pinned package and real
Prettier fixtures were provisioned offline with lifecycle scripts disabled.
Slowest group: known-fix correctness/selection contracts, 76.377 s. These are
test wall-time records, not performance benchmark claims.

## Generated-input contract regressions

`tests/execution.rs` adds uniqueness (including long arrays), whole-string
patterns, literal samples in timed calls and virtual enum imports. Each failed
before support (exit 3). Targeted passes: 30.77 s uniqueness, 3.99 s pattern,
3.73 s timed samples, 1.38 s virtual imports; Node invocation/checking dominates.
`tests/cache.rs` now checks the actual slowdown reason before editing a cached
entry; that assertion failed before the label fix (6.02 s), then passed (6.78 s).
Grammar/placement unit tests cover unsupported patterns, samples outside a
pattern, enum domains and unknown unique fields. No containment probes added.
The first full gate exposed default-string bound and post-timing fixture
regressions from an unnecessary new built-in long edge. Built-in edges stay
unchanged; explicit samples provide empty/Unicode/long content without changing
the default bounded-string contract.

## SQL shape contracts

`src/sql.rs` adds four unit contract groups: scoped multiple/nested CTEs,
VALUES/SELECT INSERT and writing gates, deterministic temporal/JSON expressions,
and parameter ceilings (default 16, 17 opt-in, hard maximum 64). All four failed
before implementation; 23 SQL unit functions pass after support (0.02 s without
server-dependent checks). Real-server checks belong to the complete gate.
`tests/postgres_review.rs::phase_two_cte_insert_temporal_json_and_parameter_contracts`
passes in 6.69 s on its disposable PostgreSQL fixture: nested CTE equivalence,
JSON set functions/aggregates and temporal values, INSERT final-state differences
with identical RETURNING rows, data-modifying CTEs, 64 real typed parameters, and
unchanged template contents. SQL setup, scratch cloning and rollback dominate.

## Explicit template adoption contracts

`tests/pg_adopt.rs` checks CLI alternatives, own-role/idleness requirements,
connection preservation, missing names on the supplied server, an existing name
outside the new-import prefix, unchanged OID/data/settings, no stale sweep, and
use of the adopted template. A second disposable server proves that a database
existing only there is never discovered or marked through the first server URL.
Set both `SNAIL_TEST_PG_URL` and `SNAIL_TEST_PG_OTHER_URL` to exercise that check;
the PostgreSQL CI job provisions both services. CLI regression failed before
`--adopt` existed (exit 2), then passed in 0.79 s with the ordinary unavailable
server exit 6. Real-server timing is recorded after validation below.

Real-server adoption matrix: 3 functions passed, 19.86 s with both disposable
servers configured. The ownership contract additionally executes under an
effective dedicated non-superuser role, refusing missing CREATEDB and succeeding
after granting it. Slowest step is ordinary precise evaluation of the newly
adopted fixture; the marking operation itself performs no query timing.

Review regressions: 10 string samples must not hide the empty edge; finite
31/37/62-member enum, pattern and sample domains reject member-zero bugs both
before and during timing; unique sample-key arrays must not collapse to one
row through shared ordinals. Each failed with its previous behavior, then
passed. Pattern validation of `a*` repeated 16 times against 64 4096-character
samples failed the one-second contract before (18.16 s), then passed (0.26 s
including the grammar test). An exhaustive small-input reference cross-checks
interval-NFA matching. Reserved virtual export/member names fail schema
validation. No containment probes were added.

Temporal-cast provenance regression: parentheses, chained text casts,
concatenation, text columns/subqueries and text parameters cannot produce a
clock-relative date. Fixed/typed temporal sources, complete fixed ISO literals,
infinity, typed temporal parameters and explicit-format date parsers stay
allowed. The contract failed before the fix and passes afterward; the full
SQL unit family contains 24 passing functions (0.02 s without the real-server
fixture, which is exercised again by the full gate).

Implicit-clock regressions also reject raw relative keyword literals in
comparison, CASE and COALESCE contexts, including padded/mixed-case, E escapes,
dollar quotes and decoded U& strings. Explicitly text-typed literals and
explicit-format date parsers remain allowed. New refusal contract failed
before this fix; all 25 SQL unit functions pass afterward (0.02 s).

Synthetic sample contracts cover wide separated winners, overlapping losers,
narrow intervals whose bounds miss the floors, inclusive conservative
boundaries, and the precise minimum of 8 fresh samples; no clock is read.
Actual generator accounting covers 130calibration/timing batches plus 130
confirmation batches (131,104 distinct integer/finite-number/unscaled-string
values per type, 393,312 total), with zero within/across-batch repeats (0.45 s).

Calibration preserves a shared input count for every variant. The baseline
keeps its per-mode work target (20 ms precise, 2 ms quick), while the fastest
observed body targets a 1 ms floor,
subject to the unchanged input-memory and slowest-variant wall caps. Two
calibration batches are excluded from measured samples. Fresh cached-winner
confirmation likewise calibrates two checked batches before 8–128 fresh measured pairs in precise (until a bound decision or
budget/sample cap), or 3 in quick. Tiny helpers are not exempt from timing qualification.

## Adoption-state and test-accounting contracts

Three CLI restrictions and one same-object-lock catalog recheck fail before
rejecting native PostgreSQL templates, disabled connections and foreign comments.
They pass afterward; the full two-server adoption target is 6/6 (7.52 s), with
identity/data/flags and unrelated databases preserved. The locked check is 0.15 s.

Seven pure Python result-accounting contracts run before Cargo in
`scripts/test.py`; two fail before the skip fix and all pass afterward (0.001 s).
Successful captured tests with an explicit `SKIP` line count as skipped, not
passed. Failed/ignored tests are never hidden, duplicate markers count once,
and counts still reconcile with discovery. A one-server adoption target proves
the two-server self-skip: 13 discovered,12 passed,1 skipped (17.624 s including build).
`TOTAL` includes the Python contracts, and every count tuple now has
passed/failed/ignored/skipped columns. The full gate supplies both independent
throwaway servers, so none of those contracts is skipped.

## Query-count trusted-test contracts

Provision `tests/query-count-fixture` with `npm ci --ignore-scripts` (test setup
only). The primary disposable server must use
`-c shared_preload_libraries=pg_stat_statements`; leave the second disposable
server unpreloaded for the exact missing-preload refusal. Query-count tests are
serial in the full gate and exercise real `pg@8.16.3` queries, never sandbox
probes. Use `cargo test --locked --offline --test query_count -- --test-threads=1`
for the targeted group. No runtime package installation is permitted.

| Date | Type / file | Wall time | Slowest step | Lesson |
|---|---|---|---|---|
| 2026-12-20 | Trusted repository-test query counts, `tests/query_count.rs`, `tests/query-count-fixture` | 4 contracts, 8.56 s | N+1 matrix: 12 fresh clone/copy executions | Disable tracking only in the monitor session; scoped reset after setup means exactly 6 versus 2 calls with 10 rows each. Copy dependencies rather than link them; assert env scrubbing and source bytes/mtime/mode independently. |

Follow-up targeted validation: 3 pure query-count units pass (0.01 s); the four
real-server contracts pass in 8.88 s, including a child process killed with its
test group, whole-file lexical refusal and copy-confined npm executable links.
Statistics observation now refuses evictions/global resets and leftover sessions;
setup-error cleanup uses the ordinary explicit cleanup path.

First complete query-count gate: **282 discovered, 279 passed, 3 failed, 0
ignored/skipped**, 266.724 s. The query-count group itself passed 4/4 in 8.239 s.
Two doctor contracts exposed the added structured check and ordinary-role
visibility of `shared_preload_libraries`; doctor now checks the extension's
registered GUC without requiring settings-read privileges, and the structure
assertion includes the new check. The other failure was the existing explicit
`template has open connections` refusal during fixture import, not a candidate
mismatch. Dedicated immutable test servers disable autovacuum at startup; no
production idleness checks, timeouts or connection guards are relaxed. The CI
query-count server uses the same fixture-only startup setting.

Final full gate: **282 discovered, 282 passed, 0 failed, 0 ignored, 0 skipped**
in **270.942 s** (7 Python accounting contracts, 113 Rust unit tests, 162 Rust
integration contracts; doctests also pass). The query-count group passed 4/4 in
8.280 s. `cargo fmt --check`, `cargo clippy --locked --offline --all-targets --
-D warnings`, and `cargo build --locked --offline` pass. Both dedicated
PostgreSQL containers were stopped after an independent fixture replay.

| Variant | Test exits (two repeats) | Calls | Rows | Distinct statements | Selection |
|---|---|---|---|---|---|
| original | 0, 0 | 6, 6 | 10, 10 | 2, 2 | baseline |
| batch | 0, 0 | 2, 2 | 10, 10 | 2, 2 | winner |
| tie | 0, 0 | 2, 2 | 10, 10 | 2, 2 | later manifest tie |
| broken | 1, 1 | 0, 0 | 0, 0 | 0, 0 | test failed |
| rows | 0, 0 | 3, 3 | 110, 110 | 3, 3 | row-growth guard |
| unstable | 0, 0 | 2, 3 | 10, 11 | 2, 3 | nondeterministic query count |

## Disposable-server and clone-login contracts

`tests/query_count.rs` now serializes its server-wide fixture changes. A new
unrelated-database contract failed before the guard (exit 0 instead of 6), then
passed in 1.08 s. The clone-only LOGIN audit failed against the old administrator
URL, then passed in 2.00 s; the PUBLIC CONNECT refusal likewise failed before
(exit 0 instead of 6), then passed in 1.38 s. Audits inspect role flags,
`has_database_privilege`, parameter SET permission, fresh credentials, clone-local
DDL and role deletion; no sandbox-escape tests are used.

The fixture administrator explicitly applies `tests/query-count-fixture/provision.sql`
to its **new disposable server** and revokes PUBLIC CONNECT on each imported
fixture template. The evaluator never changes CONNECT on system/template/other
databases. The ordinary-role doctor fixture explicitly grants/revokes its own
CONNECT permission, rather than relying on PUBLIC.

The independent-counter regression first selected the low-count candidate
incorrectly, then passes after recording per-clone transaction/tuple deltas
(2.94 s). Its explicit fixture parameter permission permits utility bookkeeping
without statement tracking; independent counters still see 20 transactions.
The prior 10-contract group passes in 17.02 s (one missing-secondary-server skip
in this targeted invocation), plus four pure units in 0.01 s. Signal contracts
assert the LOGIN exists before INT/TERM and that both clone/role disappear;
stale-role contracts retain an unmarked control role and drop marked old roles
only after stale clone dependencies are removed.

Role-wide accounting replaces the workload-dependent database-counter heuristic:
its isolated two-database unit failed first (2 calls observed instead of 4), then
passed in 0.35 s after filtering all database IDs by the test role's userid.
Permissions, not inferred transaction/tuple ratios, protect tracking/reset state;
PostgreSQL 14 remains supported. The integration matrix separately disqualifies
tracking changes, scoped resets and cross-database work, and rejects a template
that grants PUBLIC reset-function execution.

The timeout child contract now includes an ordinary detached grandchild. It
failed before marker cleanup (both detached PIDs survived the process-group
kill), explicitly removed its own leftovers, then passed in 4.26 s. Cleanup
reports the found PIDs and a copy-local JSON record. A normal-exit contract also
checks detached-child disqualification and leaves an unmarked control process
untouched. Inspection uses BSD-style `ps eww -U <uid>` on macOS/Linux, never logs
command/environment text, and fails closed if unavailable.

### CI skips are explicit failures

`SNAIL_CI=1 python3 scripts/test.py` fails on every self-skip or ignored test
unless an exact target/test **and diagnostic** is listed in
`tests/ci-skips.json`, with a reason. CI selects no exemption profile: the
macOS job provisions two owned PostgreSQL instances and runs the full strict
gate, including dependency-linked query-count tests. The optional local
`SNAIL_CI_SKIP_PROFILE=macos-without-postgres` profile is only for machines
without those fixtures. Formatter/package fixtures have no exemption. Uncaptured SKIP diagnostics, unnamed ignored summaries, and unknown
profiles fail closed. Python contracts may not skip.

The PostgreSQL job captures `--show-output` (including successful test output)
and invokes `python3 scripts/test.py --check-log <log>`: this zero-skip checker
also fails on ignored tests, missing summaries or failures. Both CI jobs set
`SNAIL_CI=1`; shell pipefail preserves Cargo failures. The SQL doctor adoption
target is included. Linux also checks that dependency links refuse before any
repository test is run; dependency-backed tests execute on macOS.

The nine original synthetic policy contracts failed before enforcement; all
18 runner contracts now pass. Exact-test verification exercised all 31 DB-only
self-skips without URLs: the profile accepted each expected diagnostic, an empty
allowlist rejected all 31, and none was counted as a pass. Nine older DB skips
had previously bypassed libtest capture via direct stderr writes; captured
`eprintln!` now gives them per-test attribution. The older reported 12 macOS DB
skips were therefore 21 actual skips, not 12. Main's formatter workflow already
used `SNAIL_TEST_PRETTIER_PACKAGE`; no obsolete prefix was present there.

### Concurrent clone publication and credential statements

The publication-barrier unit failed before the fix because CONNECT inspection
crossed an unfinished publisher's advisory lock. Afterward it waits until the
clone loses PUBLIC CONNECT (0.48 s). A two-process query-count contract checks
both invocations finish and select the batch candidate (4.08 s). Database units
share a fixture mutex so intentional unpublished-clone states cannot interfere
with other database fixtures.

The password-statistics unit failed before client-side verifiers/utility
suppression, then passed (0.13 s). A separate pure contract verifies CREATE ROLE
contains a SCRAM verifier, not the plaintext password, independently of tracking
configuration; the real-driver role unit also verifies login interoperability.
The two new DB units and parallel integration contract have exact macOS skip
exemptions with PostgreSQL counterpart coverage (35 exemptions total).

A measurable-floor timing contract had been listed as parallel-safe and failed
under CI contention even though the original correctly remained selected. It is
now serialized without weakening its assertion; a runner contract failed before
that scheduling correction. There are 20 runner contracts.

The complete gate exposed one older scratch-cleanup unit that omitted both the
shared database-fixture mutex and a missing-URL diagnostic. It could overlap the
publication fixture and silently count as passing on macOS. It now shares the
mutex and reports an exact covered exemption. A failing-before runner contract
checks PostgreSQL environment guards for captured skip diagnostics.

## Relative source contracts

`tests/relative_imports.rs` checks recursive TS/JS imports, default exports,
native namespaces/live bindings, importer-local package versions, initialization
refusals and metadata-only doctor/init diagnostics. Use quick mode for execution
correctness, not precise timing qualification. Seven contracts took 9.30 s warm;
the first parser-dependency build took 14.43 s (the slowest phase).
`src/relative_imports.rs` has two parser/purity contracts (under 0.01 s, 5.93 s
cold test linking). All fixtures are self-contained; no containment probes are
part of this test class.

## Correctness regression proofs

`tests/review_regressions.rs` loads the small self-contained modules in
`tests/review_regressions/`: receiver/template/class context, unresolved original
bindings, keyset preconditions, distinct arguments, return/throw and
null/undefined. Nine proofs passed in 2.28 s; the slowest phase is CLI startup
and correctness checking. Execution proofs use quick mode. No private fixtures,
installed packages, containment probes or precise performance runs are needed.

The complete 1.5.0 strict gate passed 360/360 tests, zero failures/ignored/skips,
plus doctests and 20 runner-policy contracts in 385.986 s. The slowest serial
group was known-fix qualification (69.355 s). Locked offline build, fmt and
all-target clippy with warnings denied passed. Both disposable PostgreSQL 18
fixtures were stopped afterward.

Patch source-graph freshness is checked after measurement: changing an imported
module must return exit 3, retain the refusal report and remove patch output.
Five patch unit contracts passed in 0.05 s; five integration contracts passed
in 8.27 s (qualification dominates). The graph guard also preserves successful
emission with an unchanged transpiled TS module.

## Post-call arguments and sharing

`tests/review_regressions/mutation.json` is a copy/reverse correctness case: an
in-place reverse must fail even when return values match. The thirteen contracts in
`mutation.rs` also cover return/input aliasing, shared return nodes, equal-looking
input-node replacement, equivalent allowed mutation, timed-only mutation and
owned mock-spy state. Initial 15 regression proofs passed in 21.56 s; CLI checks
and quick-mode timing dominate. The strict signature-shape unit passed in under 0.01 s. Identity anchors
are prepared before calls; post-call graph encoding is outside the timed region.

Streaming argument snapshots retain the 100,000-row quick-mode completion
contract without another input-sized canonical tree (7.00 s). The related mock
contracts passed 3/3 in 6.34 s; package closure/cache invalidation passed in
43.92 s, async known-fix qualification in 26.25 s and the unverified-winner budget
contract in 9.31 s.

The 1.5.1 strict suite passed **371/371**, zero failed/ignored/skipped, in
514.760 s, plus doctests and all 20 runner-policy contracts. Setup/build took
17.007 s and parallel isolated groups 21.679 s. The slowest group was execution
(45 tests, 97.170 s); all 16 review regressions passed in 16.172 s. Formatting,
all-target warning-denying clippy and locked/offline build passed. PostgreSQL
contracts used disposable primary/secondary servers, stopped after the suite.

## Microtask quiescence

The deferred-mutation fixtures `tests/review_regressions/late3.json` and
`lateasync.json` require refusal after nested promise callbacks mutate arguments.
Sync depths 3/50 and async depth 200 are covered; both non-mutating controls must
pass. Both mutation contracts reported `passed` before the host event-loop drain.
The expanded mutation set passes 10/10 in 34.05 s; CLI checks/quick-mode timing
are the slowest step. The captured host turn is outside the invocation clock;
existing deadlines still bound an endless microtask queue.

The microtask-draining strict suite passed **374/374**, zero
failed/ignored/skipped, in 667.763 s, plus doctests and all 20 runner-policy
contracts. Setup/build took 17.137 s and parallel isolated groups 31.347 s.
The slowest group was execution (45 tests, 140.960 s); all 19 review regressions
passed in 37.867 s. Formatting, warning-denying all-target clippy and
locked/offline build passed; disposable PostgreSQL fixtures were stopped.

## Host scheduling and late argument state

`atomics.json`, `atomics50.json` and `finreg.json` are admission contracts: the
host-scheduling capabilities are refused before use, without forcing GC.
Five primitive-access checks require named refusal; ordinary `Atomics.add` is
still admitted. A retained-input contract changes an earlier input during a
later checked call; the end-of-phase rehash refuses it, while copying first
passes. Both admission and retained-input tests fail before these guards.
The mutation set passes 13/13 in 73.22 s (CLI checks/quick-mode timing dominate).
The 100,000-row quick-mode contract passes in 7.70 s and the three affected mock
contracts pass in 11.75 s. Existing timing and resource limits are unchanged.

The host-scheduling/quiet-recheck strict suite passed **377/377**, zero
failed/ignored/skipped, in 781.102 s, plus doctests and all 20 runner-policy
contracts. Setup/build took 17.254 s and parallel isolated groups 31.415 s.
The slowest group was execution (45 tests, 157.956 s); all 22 review regressions
passed in 76.103 s. Formatting, warning-denying all-target clippy and
locked/offline build passed; disposable PostgreSQL fixtures were stopped.

## Python correctness and admission contracts

`tests/python.rs` covers post-call arguments, return/input aliasing, equivalent
mutation controls, deferred finalizers and trace/profile registration. These are
functional contracts, not containment probes. Set `SNAIL_TEST_PYTHON` to an
explicit user-provisioned shared CPython 3.12 interpreter. The first argument
contract fails against the pre-Python schema: 0.70 s test body after 43.95 s cold
compilation, with the expected unrecognized `python` field.

`python::tests` checks selected-environment metadata and declaration-only source
analysis: four contracts passed in 4.01 s (12.48 s compilation). Submitted code is
parsed, never executed, by this metadata subprocess. Method checks preserve
multiline string content and reject used receivers or multi-method ranges.

Source adaptation now independently compares the measured AST with the original
selection, normalizing only the agreed receiver/decorator context. The initial
formatted-string contract failed (5/6 passed, 4.32 s); protecting formatted-string
token spans makes all six declaration contracts pass in 4.27 s.

The native bridge has an isolated-child unit contract for exact values and
aliases, equivalent mutation, state/callback refusals, resource failures, and
private full-GC revalidation of an earlier argument graph. Its initial seven
fixtures pass (one Rust contract, 25.98 s; compile 6.94 s). Child startup and
selected-runtime inventory checks dominate this contract. The GC fixture is
internal and independently exercises the guard; manifest admission still refuses
its finalizer/default constructs. No candidate can enable this fixture, and no
candidate invokes GC. Execution manifests remain disabled until the isolated
worker and selection integration are complete.

The related declaration/native set passes **7/7** in 29.42 s (compile 2.46 s).
A focused exception-class contract then failed in 3.59 s: identity admission must
not invoke a custom metaclass hash. Comparing strongly pinned class pointers
fixes it. The expanded native contract passes all ten isolated fixtures in
36.38 s (compile 3.05 s), including private trace/profile function/object state
changes that do not alter the public getter's `None` result. No state is reset
and no timing is retained after a violation.

The positive isolated-function contract installs deny-default Seatbelt and an
inherited-or-lower CPU limit before Python source initialization. It runs normal
container/numeric/Unicode work, loads the six pinned standard-library native
extensions, and completes private GC/argument checks. The eleven-fixture native
set passes in 5.62 s (compile 10.49 s); the focused isolated import control passes
in 0.73 s (compile 1.50 s). Runtime reads are exact files and directory entries,
not an environment/site-packages prefix grant. SHA-256 is optimized in the
development profile so unchanged worker deadlines include identity validation;
no request, shared wall, test timeout, sampling or calibration limit changed.

Literal-input representation contracts (`src/json_input.rs`) verify dictionary
insertion order, exact wide integers, distinct integer/float and signed-zero
values, legacy configuration canonicalization, and refusal of reserved JSON
metadata fields. Changed tests: 3/3, <0.01 s (compile10.31 s). Related library
contracts:145/145,6.14 s (compile0.31 s). Python literals are preserved while
configuration keys remain canonical. Builds/tests remain locked and offline;
ordering support requires the dependencies recorded in the lockfile to be cached.

Native literal materialization (`src/python/inputs.rs`, `src/python/native.rs`)
keeps integer/float kinds, dictionary order, null versus absent optional fields,
and UTF-16 surrogate data. Exact Unicode storage is converted directly in the
native adapter without registered codec callbacks. Literal contracts:2/2 in
<0.01 s (compile4.67 s); related Python library contracts:9/9 in5.65 s.
The extended native value control passed1/1 in0.59 s (compile2.75 s), including
lone-surrogate/astral string bytes and typed ordered-dictionary materialization.

Native input-policy conformance (`src/python/input_policy.rs`) compares bounded
neutral case descriptions with the existing input generator, reusing its source
rather than a second reference implementation. It covers edge/seeded/coverage
and fresh batches, integer/float mapping, nullable/optional fields, Unicode field
ordering, patterns/samples, nested scaling and finite unique-key domains.
The reference runtime is a test dependency only. The native generator has no
runtime dependency on it. A failing-before scaled-batch optional-field mismatch
was fixed by selecting freshness witnesses only for unscaled inputs, as required
by the common policy. Changed tests:2/2 in0.19 s (compile5.38 s); related Python
library contracts:11/11 in5.79 s (compile0.09 s). No timing claims.

JSON feature compatibility: `src/cache.rs`, `src/json_input.rs`, `src/sql.rs`
and `tests/execution.rs` retain legacy manifest/cache identities, floating-point
parsing/serialization, JS negative-zero/NaN outcomes, and typed SQL wire-row
fingerprints. A cache-reference contract failed before explicit recursive key
sorting. Cache contexts, package graph/workload hashes and check digests now
canonicalize keys explicitly; report metadata does too. Number normalization
uses typed legacy deserialization exactly once; canonical key sorting never
reparses decimal digits. The floating-point contract includes boundary values,
integer/float distinctions and non-finite report serialization.

Changed contracts: cache1/1,0.01 s (compile3.51 s); JSON4/4,<0.01 s
(compile0.10 s); SQL1/1,<0.01 s (compile0.08 s); JS1/1,3.63 s
(compile7.88 s). Related library152/152,6.01 s (compile0.10 s), no ignored
contracts. SQL equality here is a wire-format unit contract, not a database
transaction claim. These are correctness checks, not performance measurements.

Reserved JSON field refusals name the decoded offending key and retain exit4;
`json_input::tests::reserved_metadata_keys_are_refused_not_reinterpreted`1/1,
<0.01 s (compile1.62 s). The input-limits guide documents both keys and the
string-value control.

Private timezone control accepts only the two declared correctness zones and
uses the captured native callable, with interpreter-state checks around sealed
switches. Native value control1/1,0.50 s (compile4.17 s); related Python11/11,
5.64 s (compile3.80 s). This validates the bridge controls, not an end-to-end
native worker protocol run.

Execution preparation is separated from the shared scheduler. JavaScript still
uses the same harness, bounds, source adaptation, package resolution, formatter,
policies and timing loop. Numeric edge control1/1,3.59 s (compile5.42 s);
recursive relative-source control1/1,4.55 s (compile0.36 s); contextual-range
control1/1,5.19 s (compile0.62 s). These are related correctness
checks, not new timing claims or a native execution proof.

Python AST admission records static import requests and the exact unused receiver
prefix, including inert annotations, immutable defaults and the delimiter.
The regression requires those facts rather than merely a receiver name.
Focused1/1,0.23 s (compile3.80 s); related admission7/7,0.32 s
(compile0.09 s). CLI contract invocations use a shared serial guard.

Selected-environment identity contracts require the chosen executable to resolve
to the interpreter reported by the metadata probe. Launchers are refused with a
direct-executable diagnostic. A provisioned venv fixture checks optional spacing,
last-value-wins configuration, selected-prefix retention and stale configuration
refusal. Focused1/1,0.66 s and1/1,0.44 s; related metadata/admission9/9,
0.73 s. Compilation1.74 s,0.09 s,0.10 s. Configuration identity hashes exact
UTF-8 bytes, including newline spelling; the bound is64 KiB of bytes.

Optional Python interpreter settings have a dedicated strict type. Cache context
includes them only when present. The independent historical cache/hash reference
remains unchanged:1/1,0.01 s (compile4.00 s). Related manifest contracts18/18,
0.05 s (compile0.10 s). Source-based relative interpreter paths are rebased to the
manifest directory without rewriting its raw identity material.

Native execution preparation shares the existing scheduler and authenticated
framing. Separate correctness workers use two fixed hash seeds, while timing
uses one fixed seed. Native function and parent batch-wall measurements have
independent selection evidence under the same confidence and gain predicates.
The parent-wall seam was first tested with its guard removed: an adapter-clock
winner with slower parent walls was incorrectly accepted. The regression now
passes1/1,<0.01 s (compile2.65 s); cache contracts3/3 and selection24/24,<0.01 s
(compile0.10/0.08 s). Related JS numeric CLI control1/1,3.64 s (compile6.56 s).
Native stored body summaries never replace fresh parent-wall evidence. Reports
leave the native heap cap null rather than promising a hard RSS quota.

Python CLI contracts6/6,63.17 s (compile0.10 s); related native bridge1/1,
6.38 s covering12 isolated fixtures; manifest18/18,0.05 s. The CLI report
fixture stays inside its workdir. The timezone contract checks both the process
TZ value and CPython's effective UTC offset before/after sealing, rather than
merely accepting a successful API return. It first failed0/1,0.50 s; after the
private timezone-import and C success-convention fix it passed1/1,0.49 s
(compile1.83 s). Only the pinned C timezone operation can resolve its existing
private time module; this does not admit an extra candidate import. The first
post-call mutation CLI proof passed1/1,6.39 s (compile2.15 s).

Selected-environment native prefix contract first failed0/1,0.63 s: the
interpreter used the base prefix despite selected-environment metadata. Explicit
prefix/base-prefix/executable fields, without overriding them with a base home,
now pass1/1,0.62 s (compile1.58 s). The same initializer has a bounded snapshot
search-path interface for dependency preparation. Actual native GC thresholds,
frozen count, recursion limit, switch interval and OS thread count are reported
and validated across variants and correctness hash seeds; normal GC must start
enabled. The missing-settings CLI assertion failed0/1,6.45 s; after wiring it
passed1/1,6.45 s (compile5.15 s). Related native1/1,6.66 s now covers13 isolated
fixtures (compile4.42 s); metadata/admission9/9,0.79 s (compile0.09 s).
Changed Python CLI file6/6,62.93 s (compile0.10 s); related JS numeric CLI
control1/1,3.59 s (compile0.37 s). No timeout, calibration or limit changes.

Additive-set qualification now preserves native parent-wall evidence and hashes
the full Python runtime/settings context across sets. A pure body-only-winner
counterexample failed before the fix (0/1,0.01 s). Changed workload units2/2,
0.01 s (compile2.49 s); related selection24/24,<0.01 s (compile0.10 s), and
fixture-free workload contracts5/5,55.49 s (compile3.53 s). The slowest related
step is the existing serial precise multi-set winner contract. No timing of new
submitted code in the pure regression, and no selection-floor change.

Pinned native/builtin imports: the ordinary import/from-import CLI control
failed0/1,1.34 s before admission, then exposed an overly narrow file-only
inventory assumption1.30 s. Record builtin module names alongside shared-library
identity; the reviewed APIs may be builtin or separately pinned extensions.
Source-backed dependencies remain refused until snapshot admission. The sys
from-import policy now matches attribute admission: its static unknown-name
counterexample failed0/1,0.24 s (compile2.93 s) with the guard removed, and the
guard was restored before the green run. Metadata/admission9/9,0.78 s
(compile1.35 s), followed by the changed Python CLI file7/7,68.47 s
(compile3.71 s). The slowest step is CLI check/sampling across seven serial cases.

Related native bridge after builtin inventory admission:1/1 across the existing
thirteen isolated fixtures,7.05 s (compile0.09 s). New
`tests/python_dependencies.rs` supplies ordinary offline distribution/import-root
mapping and source-stdlib correctness controls. Before graph admission:0/2,
2.26 s (compile0.43 s); both refusals name the missing mapping/graph. The slowest
step is selected-interpreter discovery and isolated CLI startup. No install,
containment fixture, resource-limit change or performance assertion is involved.

Dependency source discovery is AST-only. Its dispatcher-removal counterexample
failed0/1 in0.19 s (compile4.94 s); restored metadata/admission passed10/10 in
3.10 s. Changed offline dependency CLI contracts now pass2/2 in12.67 s
(compile2.15 s), no ignored/skipped tests. Startup keeps the full, already-pinned
bootstrap codec package instead of shadowing it with a partial snapshot. Installed
sources/resources use bounded owned snapshots, and source imports remain guarded.

Python dependency outcomes retain exception class ownership as well as qualified
names. The module-name-removal counterexample falsely admitted the wrong candidate
and failed0/1 in6.98 s (compile2.74 s); restored controls pass4/4 in25.66 s
(compile2.50 s). Matching package exceptions remain comparable. Class metadata
and bases are pinned without attribute hooks; resource-error subclasses cannot
qualify. Use the3.12 type-dictionary API for managed static builtin types.
Original source/runtime hashes are checked before result emission. Its no-op
counterexample failed0/1 in<0.01 s (compile3.08 s); restored1/1 in0.01 s.
Runtime inventory keys are canonical, while selected-environment identity retains
its explicit configuration paths. Related checks: metadata10/10,3.09 s; native
bridge13 fixtures in1/1,7.11 s; CLI7/7,71.96 s; restored owner proof1/1,6.87 s.
All counts exclude filtered tests and contain no ignored/skipped cases. Startup
and isolated CLI execution remain the dominant steps; no timing-policy changes.

Python source ranges use the selected interpreter's independent AST/token parser.
Changed source-range contracts3/3,2.81 s (compile1.33 s); the native method-range
CLI contract1/1,6.95 s (compile4.39 s). Method/default receiver restoration is
proved against the measured declaration AST, including literal contents. The
line-prefixing counterexample was rejected for changing string constants and
failed0/1 in0.45 s. The initial unsupported range path failed0/3 in0.01 s
(compile3.23 s); the fixture's interpreter must serialize as a path, not OsString.
Related source-range tests5/5,2.80 s; declaration tests10/10,3.07 s; Python CLI
8/8,78.20 s. Only structural import requests are permitted during range proof;
execution independently admits each dependency against the selected environment.

Python local-tool contracts4/4,3.48 s (compile9.82 s): explicit interpreter,
AST-only annotated-range scaffolding, and fixed-control worker readiness. Init
infers schemas only from inert string annotations; untyped or ambiguous inputs
need an explicitly authored schema. Doctor's metadata discovery stays in its
bounded parent, and the isolated child reads a bounded owned plan without a
metadata grandchild. Related tools4/4,3.44 s; patch6/6,0.59 s; init signature1/1;
metadata10/10,3.36 s; all-target warnings-denied clippy passed. Python patch
restoration passed1/1,0.47 s; bypassing method context failed0/1,0.31 s.

UTF-8 source declarations: red0/1,0.18 s; green1/1,0.36 s. A conflicting
encoding cookie is refused for selected source and dependencies; UTF-8 cookies
and BOMs retain literal values. Related metadata11/11,3.52 s, source ranges5/5,
2.76 s, dependency4/4,25.54 s, tools4/4,2.84 s and patch6/6,0.51 s passed;
clippy was corrected to use expect_err in the new contract and passed1.30 s.
A Unicode line separator inside a string is not a physical source line:
method round-trip red0/1,0.31 s; green1/1,1.33 s (compile1.35 s).
Clean-checkout offline portability checks exposed worker-only dead code when the
native adapter is absent; capability-gating fixed it without suppressing warnings.
All-target no-SDK clippy passed3.03 s; selected-SDK offline build passed18.57 s.

Monitoring admission/alias contracts: red0/1,0.24 s; green1/1,0.72 s (compile2.63 s).
A trusted state-only fixture reserves one monitoring tool without installing a
callback: bypassing registry validation gives red0/1,0.50 s; the guard restores
green1/1,0.53 s. The report fingerprints all six tool IDs/event masks. Existing
GC contracts are unchanged. All-target clippy passed4.42 s.

## SQLite semantic admission contracts

`src/sqlite/admission.rs`: four pure contracts cover exact query/snapshot identity,
BINARY non-null unique-key order, composite keys and conservative refusal.
Production schema construction is deliberately unavailable until trusted snapshot
introspection is implemented. Fabricated test facts prove admission logic only,
not database provenance. Missing-API red: 29.30 s, no tests executed; changed 4/4: 30.12 s cold and
4.19 s warm; related SQLite 19/19: 0.46 s. Independent 19/19: 22.61 s including
selected-runtime compilation. Slowest step: cold compilation, 29.53 s.
No database, timing or containment probes were added by this family.

## Non-owning SQLite worker snapshot contracts

`src/sqlite/snapshot.rs`: three contracts cover descriptor round-trip, reopening
without cleanup ownership, fresh identity/content rejection, and equal-byte inode
replacement refusal with evidence retained. Small ordinary byte fixtures establish
no database or OS-enforcement claim. Intentional fixture mutations occur outside
any installed worker boundary. Missing-API red: 2.43 s; final 3/3: 32.45 s
(0.01 s body), related SQLite 22/22: 0.71 s (0.02 s body). Compilation dominates:
31.83 s in the final run, 37.63 s maximum observed during development. These
contention-sensitive build times are not comparative performance evidence.

## SQLite scalar generation and routing contracts

`src/sqlite/input_policy.rs`, `src/manifest.rs`, `src/json_input.rs` and
`src/python/input_policy.rs` cover byte/Unicode-scalar domains, finite-real bits,
i64 boundaries, additive witnesses, independent workload validation and unchanged
Python string edges. Numeric kinds and signed zero are retained before validation.
The scalar adapter's missing-API red took 5.37 s; changed 2/2: 52.92 s;
manifest 3/3: 0.48 s; numeric 1/1: 0.15 s; shared Python policy 3/3: 0.34 s.
Independent broader SQLite controls passed 28/28 in 0.72 s (0.04 s body), JSON
controls 5/5 in 0.15 s, and Python input policy 3/3 in 0.39 s.

`tests/sqlite_routing.rs` requires a SQLite-specific context, and refuses JS
source declarations rather than selecting another backend. Pre-feature source-only
controls failed 0/2 as expected in 109.41 s; no worker executed. Current 3/3:
83.47 s; independently 3/3: 0.19 s. Compilation was the slowest step (107 s
for the pre-feature archive, 82 s for current integration compilation). These
contracts do not claim that a previously supported SQLite execution path existed.
No database or performance tests belong to this family.

## SQLite worker launch/input contracts

`src/sqlite/worker.rs` checks bounded bootstrap records, exact child/parent
identity, isolated invocation and single-thread context. Its pure identity and
harness-refusal controls never install a process policy. `tests/sqlite_worker.rs`
requires an explicit input refusal for malformed bootstrap data, before any
SQLite connection or worker policy installation. Genuine pre-feature CLI red:
0/1, 3.18 s. Related unit controls: 31/31, 40.44 s; routing and worker integration:
4/4, 50.88 s. Slowest step: integration compilation, 49.46 s. These tests do
not establish database execution or worker OS-enforcement support.

## SQLite worker policy representation

`src/sqlite/worker_policy.rs` contains pure controls for policy path quoting,
scoped read-grant representation and inherited resource-bound arithmetic. The
CPU allowance has the shared precise ceiling. These controls never install an
OS policy or change test-harness limits. Missing-API red: 5.88 s, no tests ran;
related SQLite units: 34/34, 53.14 s; routing and malformed-bootstrap integration:
4/4, 40.53 s. Slowest step: unit compilation, 52.50 s. This does not establish
owned-child database functionality or runtime containment. Linux worker policy
installation still refuses; normal SQLite execution remains unavailable.

## SQLite scoped authorizer contracts

`src/sqlite/{authorization,connection}.rs` adds four pure contracts: catalog versus
candidate reads, named read-only catalog controls, exact driver transaction
opcodes, and scope restoration after error. They do not open SQLite or alter
harness OS policy. Missing-API red: 9.76 s, no tests ran. Related units: 38/38,
59.73 s; routing/bootstrap integration: 4/4, 51.46 s. Slowest step: unit compilation,
59.05 s. Callback ownership and the existing 500 ms bootstrap deadline compile;
these tests do not establish functional connection or database execution.

## SQLite catalog representation contracts

Five pure tests in `src/sqlite/{connection,admission}/catalog.rs` cover exact typed
FULL-integrity success, name quoting, allocation accounting, strict metadata
scalars and unambiguous column lookup. Missing-API red: 6.83 s, no tests ran;
related units: 43/43, 59.04 s; routing/bootstrap integration: 4/4, 39.83 s. Slowest
step: unit compilation, 58.42 s. The opaque catalog token and sole schema factory
compile, but these controls do not open a database or establish actual catalog,
worker OS policy or query functionality. Normal SQLite execution is still refused.

## Owned SQLite metadata inspection

The two macOS contracts in `src/sqlite/worker.rs` launch the actual CLI with a
bounded self-written fixture. They exercise installed worker policy, connection
configuration, FULL integrity-check catalog provenance, ordinary BINARY unique
keys and refusal to infer total order from nullable or partial keys. Only the
child installs OS policy/resource limits. These are read-only functional and
semantic checks, not containment or write probes, and do not execute user queries.

Behavior red: 0/2, 67.25 s; clean-build green: 2/2, 62.93 s; related units: 45/45,
0.22 s; routing/bootstrap: 4/4, 2.34 s. Fresh CLI build was the slowest step,
75.61 s. Python artifact-selection controls: 3/3, 0.06 s; full runner controls:
27/27, 0.34 s. Normal SQLite execution remains unavailable; Linux policy support
is not established by these macOS controls.

The documented runner selects `SNAIL_TEST_SQLITE_WORKER_BINARY` from the fresh
Cargo JSON build output. For direct library testing, first build the CLI with
`cargo build --locked --offline --bin snail --message-format=json`, select its
single normal binary using `scripts/test.py`'s `worker_binary_artifact`, and set
that environment variable. Never guess an existing executable path. After a
successful archived-baseline build sharing a target directory, clean the package
before building the current source; timestamp freshness alone is insufficient.

## Typed SQLite outcome fingerprints

The pure result controls include canonical typed fingerprints for private worker
outcomes: storage tags, real-value bits, names, duplicate multiplicity and ordered
versus multiset policy. Non-finite results are refused. The encoding uses the
existing standard SHA-256 library; result real values do not round-trip through
JSON numbers. Missing-API red: 5.95 s; exact changed control: 1/1, 60.33 s;
related result controls: 3/3, 0.16 s. Slowest step: compilation, 59.73 s.

## Aggregate SQLite schema-fact budget

Catalog-derived facts have a separate aggregate 32 MiB allocation budget across
all tables, columns and unique-key descriptions, conservatively including their
temporary name/key containers. Checked reserves and string copies charge before
allocation; Rust catalog loops also check the existing 500 ms deadline. This is
not a hard process-RSS claim. Pure arithmetic/reserve-before-copy red: missing
API, 14.81 s; exact changed control: 1/1, 56.06 s; related units including owned
macOS catalog children: 47/47, 0.97 s; routing/bootstrap: 4/4, 2.59 s. Slowest step:
fresh CLI compilation, 68.41 s. These controls also passed after rebasing onto
version 1.6.0. Normal query execution remains unavailable.

The catalog and future query path share checked native statement ownership and
typed materialization. Refactor controls: 47/47, 42.72 s; routing/bootstrap: 4/4,
2.04 s; fresh CLI: 40.40 s. Slowest step: unit compilation, 41.39 s. These are
unchanged catalog controls, not evidence that user statements are enabled.

## Admitted prepared-batch contracts

Pure candidate-table scope controls pin one admitted table through VM lifetime,
exclude overlapping catalog/candidate scopes, restore private driver overrides,
and poison cleanup conflicts. Missing-API red: 5.66 s; changed controls: 2/2,
54.23 s; related SQLite units: 49/49, 0.95 s; routing/bootstrap: 4/4, 1.83 s.
Slowest step: unit compilation, 53.69 s. The prepared/typed-binding/read-transaction
APIs compile with these controls, but actual user-query execution is not yet
exercised or enabled. No harness constructs a readiness token or installs policy.

## Owned SQLite typed query execution

Private macOS CLI children now exercise admitted readonly SELECTs with native
NULL/int64/finite-real/UTF-8-text/BLOB binding, full typed row materialization,
reset/clear, checked transaction rollback/finalization/close and image checks.
Expected outcomes are manually constructed typed rows, including integer
extrema, embedded NUL, raw non-UTF-8 TEXT, empty TEXT/BLOB, NULLs and duplicate
multiplicity. Rebinding six cases in one transaction verifies fresh bindings;
a wrong query dropping one duplicate must have a different fingerprint.
Native invocation clocks are positive, bounded and within the worker total.
Only the owned child installs resource limits and OS policy, never the harness.

Behavior red against the previous CLI: 0/2 (new operation refused), 60.94 s.
Changed controls: 2/2, 57.43 s; related SQLite: 51/51, 0.33 s;
routing/bootstrap: 4/4, 2.39 s. Slowest step: fresh CLI compilation, 65.58 s.
An initial test-only type-inference compile failure is excluded from red
behavior evidence. A scoped package clean separated archived and live artifacts.
These are functional controls, not a production sampling/winner or Linux
capability-enforcement claim. Normal query execution remains unavailable.
