# Changelog

## 1.9.4

Refusal fixes from real use, and safer source splices for `--emit patch` and `query_count`.

- Refuse TypeScript/JavaScript candidate splices that would join or split statements through automatic semicolon insertion, change the directive prologue or hashbang, or make the composed file fail with an early syntax error (for example a redeclared top-level name).
- Allow supported SQL trimming functions and identify refused functions in diagnostics.
- Clarify workdir placement when using `--repo` and improve overlap guidance.
- Accept complete TypeScript function ranges with nested templates or destructured default parameters, and explain range refusals with line numbers.

## 1.9.3

Stricter qualification at deadlines and in workload runs, and a `timing_method` report field.

- Require clean worker teardown before timing can qualify a candidate on any
  workload input set. Preserve observed worker errors at the wall cutoff, but
  do not count a reply truncated by parent termination as a protocol error.
- Distinguish budget-incomplete cache confirmations from completed rejections
  and report the location where the evaluation stopped.
- Identify the timing method in JSON reports with `timing_method`.
- Apply the parent-wall qualification to every native backend (Python and SQLite)
  in workload runs, as standalone selection already does.
- Check late replies read after a deadline: a late mismatch fails the variant, and
  a late success never counts as timing.

## 1.9.2

Cached timings are confirmed with fresh samples at every size, and deadline handling keeps real errors decisive.

- Cached timings only nominate finalists. Recheck the largest-size gain and
  every smaller-size regression guard with fresh, matched samples.
- Report PostgreSQL sampling projections for information; the existing wall
  budget governs sampling. Give optional mismatch reruns a separate, short
  budget after timing and required checks.
- Clarify that dispatch fingerprints are maintainer test diagnostics.
- Calibrate fully cached PostgreSQL runs fresh at every scale and confirm them with
  normal batches; retain the original if that does not fit.
- Keep correctness and integrity errors of the original decisive after a deadline;
  only a real deadline cut counts as budget reached.
- Report a post-timing check cut short by the shared budget as not evaluated, not
  as a failed edge case. It still never counts as passed.

## 1.9.1

Fair timing for PostgreSQL and cached runs: oracle and diagnostic work stays off timed statements and workers, and cached hints are confirmed with fresh, equally primed actors.

- Isolate PostgreSQL oracle and diagnostic executions from timed prepared
  statements. Confirm cached hints with fresh, equally primed timing actors.
- Keep diagnostic reruns from advancing the worker oracle. Reserve post-check
  time for surviving variants and project PostgreSQL runs from representative
  batches, with a second observation before refusing an over-limit estimate.
- Preserve the same-source selection reason for native variants. Add optional
  scheduler dispatch fingerprints for timing diagnostics.

## 1.9.0

Safer timing runs, and a fix for a timing bias. Versions up to 1.8.0 gave the timed original worker extra untimed check work that candidates did not get. In serial A/A runs, a candidate that behaved exactly like the original could be selected (6 of 10 runs on 1.8.0; 0 of 10 on 1.9.0). Re-run earlier wins that were close to the selection threshold.

- Project precise sampling after calibration. Retain the original before measured
  rounds if even the minimum sample plan is estimated to exceed 10 minutes;
  report the 128-round projection as information.
- Report the existing maximum of 128 fresh samples per size in precise mode.
- Check `inputs.must_differ` pairs in TS/JS and Python; reject invalid original
  pairs and fail candidates that return equal values.
- Replay original correctness checks before sampling and name the first differing
  case. Keep the worker replay and oracle off timed workers so they start with
  the same check history.
- Do not select exact copies of the original or recognized comment-only copies
  in TS/JS.

## 1.8.0

Clearer slow-baseline handling. When the original is too slow for the per-request limit, snail now says so and explains the fix, and the limit can be raised with `limits.request_timeout_ms`.

- Report a distinct `baseline_timeout` when a request to the original exceeds the per-request sandbox timeout, instead of the generic `baseline_execution_failed` (correctness pass) or `baseline_timing_incomplete: ...` (calibration, timing, post-timing checks). The original is retained with exit 0 as before. `decision.guidance` and a `snail: baseline_timeout: ...` stderr line name the timeout, the phase and case, and how to proceed. Candidate timeouts still fail only that candidate.
- Add the optional manifest field `limits.request_timeout_ms` (1000..=60000; default 2000 quick / 5000 precise). It applies to the original and every candidate in TS/JS, Python and SQLite. Quick mode clamps it to the 8 s quick budget and prints a note. PostgreSQL SQL refuses it (exit 3) and keeps `postgres.statement_timeout_ms`. A configured value is part of the cache key and the manifest hash.
- The guidance says that one request is a whole correctness pass (with a lower bound on its calls and the resulting per-call budget) or timed batch, and that reducing the input is usually the first fix.
- A Python or SQLite original whose worker is killed by its CPU-time limit (SIGXCPU) is also `baseline_timeout`, with guidance naming that limit, instead of a generic crash.
- Timeout diagnostics now say whether the per-request timeout (`N ms request timeout`) or the shared evaluation budget ended the wait. A closed worker reply stream is never classified as a timeout.

## 1.7.0

SQLite support on macOS. snail now checks and times read-only SQLite queries over one caller-supplied template database. See the [SQLite guide](docs/sqlite.md).

- Add `language: "sqlite"` with `sqlite.template` and typed `sqlite.parameters` (integer, real, text, blob, nullable). Cases, workload sets, `code_file` ranges and `--emit patch` work as for other languages.
- Copy the template into a private read-only snapshot beneath the workdir after hashing it twice; refuse journal/WAL/SHM sidecars, changes during the copy and changes during the run. Remove the snapshot after the run and fail on cleanup errors.
- Run every variant in its own owned worker: integrity-checked read-only connection, defensive settings, fixed cache and limits, an authorizer, per-statement deadlines, and statement admission that reads the schema from SQLite itself. A refused candidate fails alone; a refused original exits 4.
- Refuse a candidate whose `LIMIT`/`OFFSET` differs from the original's (added, removed or changed): such a bound can agree on one template and return different rows on larger data. Report an unopenable or corrupt template as an invalid template (exit 3).
- Compare column names and order and exact typed cells, including duplicate rows. The original's proven total `ORDER BY` (or its absence) decides ordered or multiset comparison for every variant.
- Time binding through full row materialization on the shared scheduler with independent parent-wall confirmation. Report a fixed-template verdict, the library identity, page layout and cache budget.
- Linux and other platforms refuse SQLite execution with exit 6; there is no unsandboxed fallback.

## 1.6.0

Python support. snail now checks and times Python 3 functions in a native worker, with the same correctness-first selection as TS/JS. See the [Python runtime contract](docs/python.md). SQLite execution is not supported yet.

- Confirm Python gains with one prepared-batch parent clock, distribution-capped trusted-phase subtraction, immediate result/traceback release, and untimed result transfer. Use a separate reference worker and deterministic identity-reference release order for symmetric verification. Charge excess guard/hash/GC work and report the measured confirmable-gain estimate with per-phase excess.
- Deduplicate SDK reads/hashes within each fresh startup validation pass while retaining selection/configuration, canonical inventory identity, regular-file, size and byte checks. Keep the child's final SDK checks immediately before loading; distinguish startup-budget exhaustion from correctness exhaustion.
- Keep development/test verification optimized with assertions and overflow checks enabled; run native timing contracts against the freshly built release CLI.
- Build the CI shared Python SDK without unused OpenSSL modules; retain evidence gracefully when SDK setup fails before tests.
- Reserve Python post-check time from active primary-seed checks without double-counting the secondary seed; explain quick-budget correctness exhaustion and surrounding import/helper placement.
- Python rejects monitoring/thread instrumentation aliases and validates the interpreter monitoring registry outside invocation clocks.
- Add the Python native execution backend and its [runtime contract](docs/python.md).
  SQLite execution is not supported.
- Preserve Python JSON object order and numeric kinds. Reserve the two serde_json
  private object keys across languages and preserve legacy cache canonicalization.
- Ordered JSON adds exact dependencies equivalent 1.0.3, foldhash 0.2.0,
  hashbrown 0.17.2 and indexmap 2.15.0.

## 1.5.1

Correctness fix. Versions 1.0.0 to 1.5.0 could select a candidate that mutates
its array or object arguments differently from the original. Re-run earlier wins
for functions that take arrays or objects.

- Compare post-call arguments during correctness checks and every timed call.
  Refuse candidates that mutate arguments differently, including equal-looking
  node replacements; preserve shared references and return/input aliasing.
  Drain queued microtasks after settlement before hashing outcomes, so deferred
  mutation cannot escape the comparison. Refuse host-scheduling primitives and
  recheck retained arguments after an end-of-phase quiet period.

## 1.5.0

### 1.5.0

- Pin `oxc_allocator`, `oxc_ast`, `oxc_parser` and `oxc_span` to 0.75.0 for
  conservative TS/JS module admission.
- Recheck the complete imported source snapshot before emitting a patch. On
  refusal, retain a report with the reason and remove stale patch output.

- Keep self-contained correctness regression proofs for receiver/class context,
  unresolved bindings, keyset preconditions, distinct arguments and outcome values.

- Load bounded, read-only relative TS/JS source modules in the existing isolated
  realm, preserving native namespaces and live bindings. Refuse cycles and
  side-effecting module initialization; resolve allowlisted packages per importer.
- Name missing packages and lookup directories in doctor/init. Scaffold direct
  runtime package imports without executing installed initializers.

- Add named supplemental workloads with independent correctness, timing and
  confidence results. Require a shared qualifying candidate across generated
  inputs and every real input set, using fresh measurements.
- Add `--emit patch` for a provenance-labelled unified diff of the winning
  source range. Preserve export/class context and refuse changed source files.

- Inspect nested template interpolation code for unsupported method receiver
  and enclosing-class references. Refuse selection when any checked original
  call, including sampling checks, produces a ReferenceError.

- Refuse receiver-dependent method ranges/candidates and retain the original
  without timing when every checked original input throws or rejects.
- Refuse workspace dependency backlinks that could import uncopied source;
  require macOS for read-only dependency links. Preserve valid TS method access
  and override modifiers.

- Link installed dependency directories instead of charging them to repository
  copy limits. Add `link_readonly` for additional directories, source-tree overlap
  refusals, and read-only dependency access for trusted repository tools.
- Accept exported function/binding ranges and exactly one class method, including
  static/async/get/set forms; retain export/class context in copied replacements.
- Clarify the conservative NOT NULL policy and resolve keyset tables through the
  same search path as the measured query.

- Add `kf:keyset-row-compare` for two- and three-column SQL cursor OR chains,
  including mirrored and inclusive-final comparisons. Require matching ORDER BY
  columns/directions and clone-schema NOT NULL constraints; explain every skip.
- Add a composite-index pagination example and nullable/mixed-direction skips.
- Keep the agent guide title independent of the installed version.

## 1.4.0

- Serialize clone publication and CONNECT audits with a session advisory lock so
  parallel query-count runs do not reject each other's fresh clones.
- Create LOGINs using client-generated SCRAM verifiers; suppress utility tracking
  when permitted and atomically mark roles for cleanup, without plaintext SQL passwords.
- Keep measurable-floor timing contracts out of the parallel correctness pool.

- Fail CI on required test skips/ignored tests; allow only exact, explained
  database exemptions in the macOS job, with zero-skip PostgreSQL coverage.
  Attribute direct-stderr SQL fixture skips correctly instead of counting passes.

- Give trusted query-count tests a unique process marker; kill and report marked
  detached descendants after exit/timeout/signals and refuse incomplete cleanup.

- Refuse query-count execution unless all non-system databases are tool-owned
  marked templates/exact-name clones. Use fresh restricted clone-only LOGIN
  credentials; refuse cross-database CONNECT or statistics-parameter SET rights,
  clean roles on errors/signals, and sweep marked inactive stale roles.
- Count all database IDs for the isolated test-role identity; refuse monitoring
  memberships, reset-function execution or tracking-parameter SET authority.
  Reset/eviction epoch changes refuse as `query count not trustworthy`.
  Disposable-server CONNECT provisioning is explicit, never on a shared/dev server.

- Add strict `kind: "query_count"` manifests for trusted repository tests and ORM
  N+1 checks: fully copied repositories/dependencies, source-range replacements,
  fresh template clones, scoped `pg_stat_statements` resets, scrubbed test env,
  process-group timeouts and macOS clone-port/write containment.
- Require two passing runs with identical call counts; select by configurable
  query reduction (20% default, 10% minimum) and a per-repeat row-growth guard,
  never timing. Keep normalized statement reports only in the workdir.
- Doctor checks the statistics preload; missing preload returns exit 6 with the
  exact PostgreSQL startup flag. Add pinned real-driver fixtures and preloaded
  disposable PostgreSQL CI coverage.

## 1.3.0

- **Important — selection:** earlier versions could select a winner on noisy,
  unresolved timings. Require conservative candidate-upper versus baseline-lower
  gain floors, median floors, and existing smaller-size protection. Wide but
  separated bounds can win; the 5% width target is only a stopping/report label.
  Precise needs 8 fresh deciding samples, quick 3 is exploratory; report actual
  fixed-n coverage and predicate-specific refusal reasons. Adapt up to 128 rounds
  inside unchanged budgets, including fresh cached confirmation.
- **Important — calibration:** shared checked input counts retain baseline
  targets of 20 ms precise/2 ms quick and give the fastest observed body a 1 ms
  floor, subject to unchanged wall/input-memory caps. Cached confirmation
  excludes two checked warmup pairs and still needs fresh evidence.
- **Important — SQL intervals:** final SQL summaries now use the same
  order-statistic intervals as TS and adaptive stopping, rather than a min/max
  range in which one outlier pair could veto a real fivefold gain.

- Keep deterministic `epoch`, `infinity`, `-infinity` and `allballs` temporal
  constants available while refusing clock-relative keywords.

- Add explicit `pg-template --adopt NAME` for existing idle databases owned by
  the connected role on the supplied server, with atomic marking and precise
  refusal reasons. Refuse native PostgreSQL templates, disabled connections and
  existing foreign comments in both initial and locked checks; never overwrite
  them. Preserve database identity/data/settings; touch no others.
- Reject indirect clock-reading temporal casts through nested/computed text,
  columns, text parameters and subqueries; retain fixed/typed temporal values
  and explicit-format date parsers.

- Support nonrecursive multiple/nested SQL CTEs and explicitly writing INSERT
  VALUES/SELECT/RETURNING with rollback and final-state equality.
- Expand deterministic SQL date/time and JSON expressions while refusing implicit
  clocks and hidden default/identity execution in writing templates.
- Add `postgres.max_parameters`: default 16, configurable up to a hard max of 64.

- Preserve default string edges with samples, fully sweep finite enum/pattern
  domains, rotate finite ordinals per element/retry, report observed unique
  cardinalities, validate patterns with linear interval-NFA reachability, and
  refuse reserved object names in virtual enums.

- Add object-array `unique_by` (including the `of` item alias), bounded string
  patterns and literal samples scheduled identically in fresh timed batches.
- Generate string/numeric enums and supply frozen JSON-only named enum imports
  without filesystem reads or installed dependencies.
- Report cached losers' real gain/regression reason; reserve unconfirmed-cache
  rejection for candidates that qualified on imported numbers.

## 1.2.0

- Renamed from codeopt to snail. Crate, binary, commands, environment variables,
  scratch/template prefixes and local file identifiers use the new name.
- Default the local usage journal to `$XDG_STATE_HOME/snail/usage.jsonl`, falling
  back to `~/.local/state/snail/usage.jsonl`; `SNAIL_USAGE_LOG` overrides it and
  `off` disables it. Old environment variables are not aliases.
- For this release, stale-clone cleanup also recognizes the legacy
  `codeopt_run_` prefix, with the same exact-name, same-owner, no-connections and
  older-than-one-hour guards. New clones always use `snail_run_`.
- Prepare standalone public documentation and generic fixtures; keep private
  code in private workdirs.

- Review hardening: preserve TS diagnostics and ordinary module-named properties;
  bind package caches to source contents; defer unused require-discovery errors;
  use relative package filenames, named built-in errors and exact-file read grants.

- Add exact TS/JS `packages` capabilities and `--repo`: resolve installed packages
  and dependency closures using Node without installing or executing package code
  during resolution. Load CommonJS packages once per realm-local worker before
  timing; retain mocks, timezone checks and the no-network/no-write boundaries.
- Report versions, resolved roots, lockfile SHA-256 and exact package read grants;
  include package provenance in cache identity. Refuse missing, native and
  install-built packages and unlisted module requests before submitted code runs.
- Add pinned test-only lodash/luxon fixtures with lifecycle scripts disabled.
- Document Prettier ancestor config search through `/`, matching native Prettier.
- Diagnose missing Node with the searched PATH entry count; doctor skips the
  dependent sandbox check rather than reporting a second failure.

## codeopt 1.1.0

- Resolve Prettier config/overrides/editorconfig with the real repository path;
  explicitly skip/refuse ignored candidates, preserve bounded sanitized failure
  diagnostics, and document deterministic formatting as a requirement.
- Give scratch DROP its own 30-second forced-checkpoint budget while retaining
  the 500 ms lock timeout, ordinary non-FORCE semantics and existing retry.
  Prevent same-process scratch-name collisions on repeated wall-clock ticks.

- Format every TS/JS candidate with detected repo Prettier before correctness,
  style, cache and timing checks. Refuse formatter failures; stdout winners are
  exactly the measured formatted bytes. Formatting uses the same no-network,
  copied-repository trusted-tool profile and preserves the original repository.

- Protect source/manifest inodes; include held-lock read-only regressions. Reset per-record dropped counts using race-safe
  acknowledgements in existing lock metadata.

- Reject nonlive lexical source ranges and unrelated overloads; protect source
  and manifest inodes from all usage targets. Completed test reports require
  exact size coverage; positive winner tests run precise, separate from budget tests.

- Add `snail init --lang ts|sql`, stdout or contained atomic `--out`, optional
  read-only source ranges, and conservative simple parameter scaffolding.
- Document unsalted usage-hash privacy limits; retry journal lock contention for
  ~50 ms and report dropped records since the prior successful append in the next successful entry.

- Quick-mode regression tests now accept safe, explicitly budget-limited runs
  instead of requiring exactly three samples under host load; correctness and
  unverified-winner refusals remain asserted.

- Accept read-only `code_file` inclusive line ranges for original/candidates,
  with file-hash/range report provenance and strict one-function/statement gates.
  `--manifest FILE` resolves ranges against the manifest directory.

- Add bounded `snail doctor [--pg-url URL] [--json]` readiness checks (exit 7).
- Add opt-out, private, size-capped local metadata-only usage journaling; no
  source, paths, names, URLs or error text. Logging never changes the exit code.

## codeopt 1.0.0

The five v1 implementation steps, shipped together as the first stable CLI:

1. **Manifest and reports:** strict JSON manifest v1, fixed exit codes, required
   workdir, deterministic hashing, atomic contained reports, code-only stdout
   and pure largest-size gain selection (>=10% and >=1 µs, with small-size guards).
2. **TS/JS execution:** macOS Seatbelt + official Node 24+ permission boundary,
   deterministic explicit/generated typed checks, sync/async/error/mock equality,
   fresh per-batch inputs, every timed output checked, calibrated timing,
   same-context post-checks and copied-repository style checks. Added recursive
   optional/nullable and nested-array correctness coverage and scalar freshness.
3. **PostgreSQL:** caller-provisioned tool-only templates, isolated scratch clones,
   allowlisted SQL, rollback-only evaluation, exact NULL/type/state comparisons,
   peer ordering, long-array checks, owned signal cleanup, scoped stale cleanup,
   plaintext-remote opt-in and SQL timing/EXPLAIN reports.
4. **Known fixes and diagnostics:** conservative async-loop/batch, keyset and
   IN-to-ANY proposals, ordinary untrusted-candidate checks, binding adapters,
   opt-outs and readable first-difference paths. Public runnable fixtures.
5. **Quick/cache/release:** shared quick wall budget with exploratory verdicts,
   complete-round retention and mandatory checks; 2 ms exploratory sample targets;
   contained atomic hash/timing-only cache with precise-to-quick reuse, explicit
   precise timing opt-in, no-cache/clear-cache flags, SQL data fingerprints and
   bounded LRU; statement-boundary matcher fix, hashed bounded diagnostics,
   correctness-not-winner regression assertions; discovered/count-reconciled test
   groups with parallel isolated refusals and serial timing/DB work; quick start,
   stable version string and release documentation. No release tag is created.
